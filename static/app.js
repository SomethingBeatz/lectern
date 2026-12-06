/* Lectern front end: library, reader, read-aloud player and study assistant. */
const $ = (sel) => document.querySelector(sel);
const store = {
  get(k, d) { try { const v = localStorage.getItem("lectern." + k); return v === null ? d : JSON.parse(v); } catch { return d; } },
  set(k, v) { try { localStorage.setItem("lectern." + k, JSON.stringify(v)); } catch { /* private mode */ } },
};

const state = {
  docs: [],
  currentId: null,
  loadedVersion: null,
  ai: false,
  selected: new Set(store.get("selected", [])),
  chat: [],          // [{role, content, display?, quote?}]
  chatId: null,      // saved conversation id, once there's something to save
  busy: false,
  pendingSelection: null,
};

const MATH_DELIMS = [
  { left: "$$", right: "$$", display: true },
  { left: "\\[", right: "\\]", display: true },
  { left: "\\(", right: "\\)", display: false },
  { left: "$", right: "$", display: false },
  { left: "\\begin{equation}", right: "\\end{equation}", display: true },
  { left: "\\begin{align}", right: "\\end{align}", display: true },
];
const renderMath = (el) => renderMathInElement(el, {
  delimiters: MATH_DELIMS, throwOnError: false, strict: "ignore", trust: false,
  ignoredTags: ["script", "noscript", "style", "textarea", "pre", "code", "option"],
});

function toast(msg, ms = 4000) {
  const t = $("#toast");
  t.textContent = msg; t.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (t.hidden = true), ms);
}

/* In-app confirmation. The browser's confirm() isn't shown by the desktop app's web view. */
function confirmDialog(title, message, okLabel = "OK") {
  const dlg = $("#confirm-dialog");
  $("#confirm-title").textContent = title;
  $("#confirm-message").textContent = message;
  $("#confirm-ok").textContent = okLabel;
  dlg.showModal();
  $("#confirm-cancel").focus();
  // Answer straight from the buttons (and Esc) rather than the dialog's "close"
  // event, which some web views don't deliver reliably.
  return new Promise((resolve) => {
    const finish = (answer) => {
      $("#confirm-ok").onclick = $("#confirm-cancel").onclick = dlg.oncancel = null;
      if (dlg.open) dlg.close();
      resolve(answer);
    };
    $("#confirm-ok").onclick = () => finish(true);
    $("#confirm-cancel").onclick = () => finish(false);
    dlg.oncancel = (e) => { e.preventDefault(); finish(false); }; // Esc
  });
}

async function api(path, opts = {}) {
  const res = await fetch(path, opts);
  // Signed out (or the session ended): back to the sign-in page.
  if (res.status === 401 && state.user) { location.reload(); throw new Error("Please sign in."); }
  if (!res.ok) {
    let msg = res.statusText;
    try { msg = (await res.json()).detail || msg; } catch { /* not JSON */ }
    throw new Error(msg);
  }
  return res.json();
}

const escapeHtml = (s) => s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

/* ======================================================== display prefs */
function applyPrefs() {
  const theme = store.get("theme", null);
  if (theme) document.documentElement.dataset.theme = theme; else delete document.documentElement.dataset.theme;
  document.documentElement.style.setProperty("--read-size", store.get("size", 19) + "px");
  document.documentElement.dataset.font = store.get("font", "serif");
  $("#font-family").value = store.get("font", "serif");
}
$("#font-up").onclick = () => { store.set("size", Math.min(32, store.get("size", 19) + 1)); applyPrefs(); };
$("#font-down").onclick = () => { store.set("size", Math.max(14, store.get("size", 19) - 1)); applyPrefs(); };
$("#font-family").onchange = (e) => { store.set("font", e.target.value); applyPrefs(); };
$("#theme-toggle").onclick = () => {
  const dark = getComputedStyle(document.documentElement).colorScheme.includes("dark");
  store.set("theme", dark ? "light" : "dark"); applyPrefs();
};
$("#assistant-toggle").onclick = () => {
  const hidden = $("#layout").classList.toggle("no-assistant");
  $("#assistant-toggle").setAttribute("aria-pressed", String(!hidden));
  store.set("assistantHidden", hidden);
};
if (store.get("assistantHidden", false)) $("#assistant-toggle").click();

/* ======================================================== library */
const KIND_LABEL = { pdf: "PDF", docx: "DOCX", tex: "TEX", md: "MD", txt: "TXT" };

function docStatus(d) {
  if (d.status === "converting") return `<span class="spinner"></span>Converting…`;
  if (d.status === "error") return `Couldn't open this file`;
  if (d.enhancing) {
    const p = d.progress || {};
    return `<span class="spinner"></span>Reading maths with AI${p.total ? ` ${p.done}/${p.total}` : "…"}`;
  }
  if (d.kind === "pdf") return d.source === "ai" ? `${d.pages || ""} pages · maths by AI` : d.source === "pdf-maths" ? `${d.pages || ""} pages · maths from text` : `${d.pages || ""} pages · text only`;
  return { docx: "Word document", tex: "LaTeX", md: "Markdown", txt: "Text" }[d.kind];
}

function renderLibrary() {
  const list = $("#doc-list");
  list.innerHTML = "";
  $("#library-empty").hidden = state.docs.length > 0;
  for (const d of state.docs) {
    const li = document.createElement("li");
    li.className = "doc-item" + (d.id === state.currentId ? " active" : "");
    li.innerHTML = `
      <input type="checkbox" title="Give this document to the study assistant" aria-label="Use ${escapeHtml(d.name)} in the assistant" ${state.selected.has(d.id) ? "checked" : ""}>
      <div class="doc-icon ${d.kind}">${KIND_LABEL[d.kind]}</div>
      <div class="doc-meta"><div class="doc-name" title="${escapeHtml(d.filename)}">${escapeHtml(d.name)}</div>
        <div class="doc-status ${d.status === "error" ? "err" : ""}">${docStatus(d)}</div></div>
      <button class="icon-btn doc-del" title="Remove from library" aria-label="Remove ${escapeHtml(d.name)}">
        <svg viewBox="0 0 24 24"><path d="M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3"/></svg></button>`;
    li.querySelector("input").onclick = (e) => {
      e.stopPropagation();
      e.target.checked ? state.selected.add(d.id) : state.selected.delete(d.id);
      store.set("selected", [...state.selected]);
      renderContextChip();
    };
    li.querySelector(".doc-del").onclick = async (e) => {
      e.stopPropagation();
      const ok = await confirmDialog(`Remove “${d.name}”?`, "It will be deleted from your library. The original file on your computer isn't affected.", "Remove");
      if (!ok) return;
      try { await api(`/api/docs/${d.id}`, { method: "DELETE" }); }
      catch (err) { toast(`Couldn't remove it: ${err.message}`); return; }
      toast(`Removed “${d.name}”`);
      state.selected.delete(d.id); store.set("selected", [...state.selected]);
      if (state.currentId === d.id) closeDoc();
      refreshDocs();
    };
    li.onclick = () => openDoc(d.id);
    list.appendChild(li);
  }
  renderContextChip();
}

let pollTimer = null;
async function refreshDocs() {
  state.docs = await api("/api/docs");
  for (const id of [...state.selected]) if (!state.docs.some((d) => d.id === id)) state.selected.delete(id);
  renderLibrary();
  const cur = state.docs.find((d) => d.id === state.currentId);
  if (cur && versionOf(cur) !== state.loadedVersion && !Reader.playing) openDoc(cur.id, { keepScroll: true });
  const busy = state.docs.some((d) => d.status === "converting" || d.enhancing);
  clearTimeout(pollTimer);
  if (busy || (cur && versionOf(cur) !== state.loadedVersion)) pollTimer = setTimeout(refreshDocs, 1500);
}
const versionOf = (d) => `${d.status}|${d.source}|${!!d.enhancing}|${d.progress?.done ?? ""}`;

/* ======================================================== uploads */
async function uploadFiles(fileList) {
  const files = [...fileList];
  if (!files.length) return;
  const form = new FormData();
  files.forEach((f) => form.append("files", f));
  try {
    const created = await api("/api/docs", { method: "POST", body: form });
    toast(`Importing ${created.length} document${created.length > 1 ? "s" : ""}…`);
    await refreshDocs();
    if (created[0]) openDoc(created[0].id);
  } catch (e) { toast(e.message, 7000); }
}
$("#import-btn").onclick = $("#welcome-import").onclick = () => $("#file-input").click();
$("#file-input").onchange = (e) => { uploadFiles(e.target.files); e.target.value = ""; };

let dragDepth = 0;
window.addEventListener("dragenter", (e) => { if (e.dataTransfer?.types.includes("Files")) { dragDepth++; $("#drop-overlay").hidden = false; } });
window.addEventListener("dragleave", () => { if (--dragDepth <= 0) { dragDepth = 0; $("#drop-overlay").hidden = true; } });
window.addEventListener("dragover", (e) => e.preventDefault());
window.addEventListener("drop", (e) => {
  e.preventDefault(); dragDepth = 0; $("#drop-overlay").hidden = true;
  if (e.dataTransfer?.files.length) uploadFiles(e.dataTransfer.files);
});

/* ======================================================== reader */
function closeDoc() {
  Reader.stop();
  state.currentId = null;
  history.replaceState(null, "", location.pathname);
  $("#doc-view").hidden = true; $("#welcome").hidden = false; $("#player").hidden = true;
  renderLibrary();
}

async function openDoc(id, { keepScroll = false } = {}) {
  const switching = id !== state.currentId;
  if (switching) Reader.stop();
  const scroll = $("#doc-scroll").scrollTop;
  const doc = await api(`/api/docs/${id}`);
  state.currentId = id;
  state.loadedVersion = versionOf(doc);
  store.set("lastDoc", id);
  history.replaceState(null, "", `?doc=${id}`);
  $("#welcome").hidden = true; $("#doc-view").hidden = false;
  $("#doc-title").textContent = doc.name;
  renderNotice(doc);

  const isPdf = doc.kind === "pdf";
  $("#view-toggle").hidden = !isPdf;
  $("#tab-readalong").hidden = !(isPdf && doc.status === "ready");
  $("#doc-original").dataset.src = isPdf ? `/api/docs/${id}/original` : "";
  // PDFs open in the last view used for PDFs (Read along at first).
  let view = switching ? (isPdf ? store.get("pdfView", "readalong") : "reader") : state.view || "reader";
  if (!isPdf || (view === "readalong" && $("#tab-readalong").hidden)) view = "reader";

  const article = $("#doc-content");
  if (doc.status === "converting") {
    article.innerHTML = `<p class="muted"><span class="spinner"></span> Converting “${escapeHtml(doc.name)}”…</p>`;
  } else if (doc.status === "error") {
    article.innerHTML = `<h2>We couldn't open this file</h2><p>${escapeHtml(doc.error || "Unknown error")}</p>`;
  } else {
    article.innerHTML = doc.html || "<p><em>This document appears to be empty.</em></p>";
    renderMath(article);
  }
  if (switching) state.raFor = null;
  setView(view, { refresh: true });
  $("#player").hidden = doc.status !== "ready" || !Speech.supported || view === "original";
  $("#doc-scroll").scrollTop = keepScroll && !switching ? scroll : 0;
  renderLibrary();
  if (doc.status === "converting" || doc.enhancing) refreshDocs();
}

function renderNotice(doc) {
  const n = $("#doc-notice");
  n.className = "notice"; n.hidden = true; n.innerHTML = "";
  if (doc.kind !== "pdf" || doc.status !== "ready") return;
  // Dismissed notices stay hidden for that document until its state changes.
  const dismissKey = `noticeHidden.${doc.id}.${doc.source}.${doc.enhance_error ? "err" : "ok"}`;
  if (!doc.enhancing && store.get(dismissKey, false)) return;
  n.hidden = false;
  if (doc.enhancing) {
    const p = doc.progress || {}; const pct = p.total ? (100 * p.done) / p.total : 5;
    n.classList.add("info");
    n.innerHTML = `<span class="spinner"></span><span class="grow">Reading the equations with AI so they display and read aloud properly. Showing plain text until it's done.</span>
      <div class="progress" aria-label="Progress"><div style="width:${pct}%"></div></div>`;
  } else if (doc.source === "ai") {
    n.classList.add("info");
    n.innerHTML = `<span class="grow">Equations were transcribed from the PDF by AI. If something looks off, compare with the original.</span>
      ${doc.enhance_error ? `<span>Some pages failed: ${escapeHtml(doc.enhance_error)}</span>` : ""}`;
  } else {
    n.innerHTML = `<span class="grow">${doc.enhance_error ? `AI conversion failed: ${escapeHtml(doc.enhance_error)}. ` : ""}${doc.source === "pdf-maths" ? "Equations were rebuilt from the PDF's text, without AI. If one looks wrong, compare with the original PDF." : "This is the PDF's raw text, so equations may be jumbled."}</span>
      <button class="btn btn-accent btn-sm" id="enhance-btn">${state.ai ? "Fix equations with AI" : "Connect AI to fix equations"}</button>`;
    $("#enhance-btn").onclick = async () => {
      if (!state.ai) return openSettings();
      try { await api(`/api/docs/${doc.id}/enhance`, { method: "POST" }); refreshDocs(); openDoc(doc.id, { keepScroll: true }); }
      catch (e) { toast(e.message); }
    };
  }
  if (!doc.enhancing) {
    const close = document.createElement("button");
    close.className = "notice-close";
    close.type = "button";
    close.title = "Dismiss";
    close.setAttribute("aria-label", "Dismiss");
    close.textContent = "×";
    close.onclick = () => { store.set(dismissKey, true); n.hidden = true; };
    n.appendChild(close);
  }
}

function setView(view, { refresh = false } = {}) {
  const changed = view !== state.view;
  state.view = view;
  $("#view-toggle").querySelectorAll("button").forEach((b) => b.setAttribute("aria-selected", String(b.dataset.view === view)));
  const frame = $("#doc-original");
  const orig = view === "original";
  if (orig && frame.src !== location.origin + frame.dataset.src) frame.src = frame.dataset.src;
  frame.hidden = !orig;
  $("#doc-content").hidden = view !== "reader";
  $("#doc-readalong").hidden = view !== "readalong";
  $("#doc-scroll").classList.toggle("showing-original", orig);
  $("#player").hidden = orig || !Speech.supported || $("#doc-view").hidden;
  if (changed) Reader.stop();
  if (view === "reader" && (changed || refresh)) Reader.prepare($("#doc-content"));
  if (view === "readalong") showReadalong(state.currentId);
}
$("#view-toggle").onclick = (e) => {
  const view = e.target.dataset.view;
  if (!view) return;
  store.set("pdfView", view);
  setView(view);
};

/* ======================================================== read along */
/* The original pages as images, with each sentence's position from the server.
   Sentences are spoken from hidden text (equations rendered by KaTeX, so they read
   properly) while their boxes are highlighted on the page. */
async function showReadalong(id) {
  const box = $("#doc-readalong");
  if (state.raFor === id) {
    if (Reader.list !== state.ra) Reader.prepareList(state.ra);
    return;
  }
  state.raFor = id;
  box.innerHTML = `<p class="ra-loading"><span class="spinner"></span> Preparing the pages…</p>`;
  let data;
  try {
    data = await api(`/api/docs/${id}/readalong`);
  } catch (e) {
    if (state.currentId !== id) return;
    state.raFor = null;
    $("#tab-readalong").hidden = true;
    toast(e.message);
    if (state.view === "readalong") setView("reader");
    return;
  }
  if (state.currentId !== id || state.raFor !== id) return;
  box.innerHTML = "";
  const pages = data.pages.map((p, i) => {
    const page = document.createElement("div");
    page.className = "ra-page";
    page.style.aspectRatio = `${p.w} / ${p.h}`;
    const img = new Image();
    img.loading = "lazy"; img.decoding = "async"; img.alt = `Page ${i + 1}`;
    img.src = `/api/docs/${id}/pages/${i + 1}`;
    page.append(img);
    box.append(page);
    return page;
  });
  const text = document.createElement("div");
  text.className = "ra-text";
  text.setAttribute("aria-hidden", "true");
  const items = [];
  for (const s of data.sentences) {
    if (s.skip || !pages[s.page - 1]) continue;
    const idx = items.length;
    const span = document.createElement("span");
    span.innerHTML = s.parts
      .map((p) => (p.m !== undefined ? (p.d ? `\\[${escapeHtml(p.m)}\\]` : `\\(${escapeHtml(p.m)}\\)`) : escapeHtml(p.t)))
      .join("");
    text.append(span);
    const rects = s.rects.map(([x, y, w, h]) => {
      const r = document.createElement("div");
      r.className = "ra-sent";
      r.dataset.idx = idx;
      Object.assign(r.style, { left: `${x * 100}%`, top: `${y * 100}%`, width: `${w * 100}%`, height: `${h * 100}%` });
      pages[s.page - 1].append(r);
      return r;
    });
    items.push({ span, rects });
  }
  box.append(text);
  renderMath(text);
  let lit = [];
  state.ra = {
    blocks: items.map((i) => i.span),
    unit: "sentence",
    mark(i, playing) {
      lit.forEach((r) => r.classList.remove("speaking", "cursor"));
      lit = items[i]?.rects || [];
      lit.forEach((r) => r.classList.add(playing ? "speaking" : "cursor"));
      const first = lit[0];
      if (!first) return;
      const r = first.getBoundingClientRect(), view = $("#doc-scroll").getBoundingClientRect();
      if (r.top < view.top + 60 || r.bottom > view.bottom - 140) first.scrollIntoView({ block: "center", behavior: "smooth" });
    },
  };
  if (state.view === "readalong") Reader.prepareList(state.ra);
}
const raBox = $("#doc-readalong");
const raGroup = (el) => el?.closest?.(".ra-sent") ? raBox.querySelectorAll(`.ra-sent[data-idx="${el.closest(".ra-sent").dataset.idx}"]`) : [];
raBox.addEventListener("mouseover", (e) => raGroup(e.target).forEach((r) => r.classList.add("hover")));
raBox.addEventListener("mouseout", (e) => raGroup(e.target).forEach((r) => r.classList.remove("hover")));
// Click any sentence to read from there.
raBox.addEventListener("click", (e) => {
  const r = e.target.closest(".ra-sent");
  if (r) Reader.play(+r.dataset.idx);
});


/* ======================================================== read aloud */
const Reader = {
  blocks: [], index: 0, playing: false, run: 0, unit: "paragraph", list: null,
  texts: null, // spoken text of every block (for Gemini voices), with the maths style it was made in

  /* Read a prepared list instead of the article: { blocks, unit, mark(i, playing) }. */
  prepareList(list) {
    this.stop();
    this.list = list; this.blocks = list.blocks; this.unit = list.unit; this.index = 0; this.texts = null;
    this.status();
  },

  prepare(article) {
    this.stop();
    this.list = null; this.unit = "paragraph"; this.texts = null;
    const sel = "p, li, h1, h2, h3, h4, h5, h6, td, th, pre, blockquote, dt, dd, figcaption";
    this.blocks = [...article.querySelectorAll(sel)].filter((el) =>
      !el.querySelector(sel) && !el.closest(".page-marker") && el.textContent.trim());
    this.blocks.forEach((el, i) => { el.classList.add("speakable"); el.dataset.idx = i; });
    this.index = 0;
    this.status();
  },

  status(text) {
    $("#p-status").textContent = text ?? (this.blocks.length
      ? `${this.playing ? "Reading" : "Ready"} · ${this.unit} ${this.index + 1} of ${this.blocks.length}`
      : "Nothing to read yet");
    $("#player").classList.toggle("playing", this.playing);
    $("#p-play").setAttribute("aria-label", this.playing ? "Pause" : "Read aloud");
  },

  mark(i) {
    if (this.list) return this.list.mark(i, this.playing);
    this.blocks.forEach((b) => b.classList.remove("speaking", "cursor"));
    const el = this.blocks[i];
    if (!el) return;
    el.classList.add(this.playing ? "speaking" : "cursor");
    const r = el.getBoundingClientRect(), box = $("#doc-scroll").getBoundingClientRect();
    if (r.top < box.top + 60 || r.bottom > box.bottom - 120) el.scrollIntoView({ block: "center", behavior: "smooth" });
  },

  async play(from = this.index) {
    Speech.cancel();
    Speech.unlock();
    const run = ++this.run;
    this.playing = true;
    try {
      if (Speech.engine() === "gemini") {
        if (!(await this.playBatched(from, run))) return;
      } else {
        let next = Speech.nodeToText(this.blocks[from]);
        for (let i = from; i < this.blocks.length; i++) {
          this.index = i; this.mark(i); this.status();
          const text = await next;
          if (run !== this.run) return;
          // Make the next part's audio while this one plays.
          next = i + 1 < this.blocks.length ? Speech.nodeToText(this.blocks[i + 1]) : null;
          next?.then((t) => run === this.run && Speech.prefetch(t));
          const finished = await Speech.speak(text);
          if (!finished || run !== this.run) return;
        }
      }
    } catch (e) {
      if (run === this.run) this.fail(e);
      return;
    }
    this.playing = false; this.index = 0;
    this.blocks.forEach((b) => b.classList.remove("speaking"));
    this.list?.mark(-1, false);
    this.status("Finished reading");
  },

  /* Gemini voices: a few long requests rather than one per sentence (free tiers allow
   * only a handful a day). The highlight follows by how far through the audio we are. */
  async playBatched(from, run) {
    const style = store.get("mathStyle", "clearspeak");
    if (this.texts?.style !== style) {
      this.status("Preparing the Gemini voice…");
      const texts = [];
      for (const b of this.blocks) texts.push(await Speech.nodeToText(b));
      if (run !== this.run) return false;
      this.texts = { style, list: texts };
    }
    const texts = this.texts.list;
    // Batches always start at the same places, so a saved clip is found again.
    const batches = [];
    for (let i = 0; i < texts.length;) {
      let end = i + 1, len = texts[i].length;
      while (end < texts.length && len + texts[end].length < 1500) len += texts[end++].length;
      batches.push([i, end]);
      i = end;
    }
    const joined = ([a, b]) => texts.slice(a, b).join("\n\n");
    let b = batches.findIndex(([a, e]) => from >= a && from < e);
    let next = Speech.clip(joined(batches[b]));
    for (; b < batches.length; b++) {
      const [start, end] = batches[b];
      // Where each block starts in the batch, as a share of its length.
      const text = joined(batches[b]);
      const starts = [];
      let pos = 0;
      for (let i = start; i < end; i++) { starts.push(pos / text.length); pos += texts[i].length + 2; }
      const first = Math.max(from, start);
      this.index = first; this.mark(first);
      this.status("Getting the Gemini voice…");
      const blob = await next;
      if (run !== this.run) return false;
      if (b + 1 < batches.length) { next = Speech.clip(joined(batches[b + 1])); next.catch(() => {}); }
      this.status();
      const onTime = (frac) => {
        let k = starts.length - 1;
        while (k > 0 && starts[k] > frac) k--;
        if (start + k !== this.index && start + k >= first) { this.index = start + k; this.mark(this.index); this.status(); }
      };
      const finished = await Speech.playClip(blob, { from: starts[first - start], onTime });
      if (!finished || run !== this.run) return false;
    }
    return true;
  },

  fail(e) {
    this.run++; Speech.cancel(); this.playing = false; this.mark(this.index);
    this.status("Couldn't read aloud");
    toast(e.message);
  },

  pause() { this.run++; Speech.cancel(); this.playing = false; this.mark(this.index); this.status(); },
  stop() { this.run++; Speech.cancel(); this.playing = false; this.blocks.forEach((b) => b.classList.remove("speaking", "cursor")); this.list?.mark(-1, false); this.status(); },
  toggle() { this.playing ? this.pause() : this.play(); },
  jump(i) {
    i = Math.max(0, Math.min(this.blocks.length - 1, i));
    if (this.playing) this.play(i); else { this.index = i; this.mark(i); this.status(); }
  },

  /* Speak an arbitrary node (selection or chat reply). */
  async speakNode(node, label, onDone) {
    this.stop();
    Speech.unlock();
    const run = ++this.run;
    this.status(label);
    const text = await Speech.nodeToText(node);
    if (run !== this.run) return;
    $("#player").classList.add("playing");
    try { await Speech.speak(text); } catch (e) { if (run === this.run) this.fail(e); }
    if (run === this.run) { $("#player").classList.remove("playing"); this.status(); }
    onDone?.();
  },
};

$("#p-play").onclick = () => Reader.toggle();
$("#p-stop").onclick = () => Reader.stop();
$("#p-prev").onclick = () => Reader.jump(Reader.index - 1);
$("#p-next").onclick = () => Reader.jump(Reader.index + 1);
$("#doc-content").addEventListener("click", (e) => {
  if (e.target.closest("a") || !getSelection().isCollapsed) return;
  const block = e.target.closest(".speakable");
  if (block) Reader.jump(+block.dataset.idx);
});
document.addEventListener("keydown", (e) => {
  if (e.target.closest("input, textarea, select, [contenteditable]") || document.querySelector("dialog[open]")) return;
  if (e.code === "Space" && state.currentId) { e.preventDefault(); Reader.toggle(); }
  else if (e.key === "ArrowDown" && e.altKey) Reader.jump(Reader.index + 1);
  else if (e.key === "ArrowUp" && e.altKey) Reader.jump(Reader.index - 1);
});

/* voice + speed + maths style */
/* Voices: natural (offline), Gemini (with a Gemini key) and this computer's own. */
let geminiVoices = false;
function fillVoices() {
  const sel = $("#p-voice");
  const opt = (value, label) => `<option value="${escapeHtml(value)}">${escapeHtml(label)}</option>`;
  const system = Speech.voices();
  let html = `<optgroup label="Natural voices (offline, free)">${Speech.KOKORO.map(([id, name, accent]) => opt(`kokoro:${id}`, `${name} · ${accent}`)).join("")}</optgroup>`;
  if (geminiVoices) html += `<optgroup label="Gemini voices (uses your Gemini key)">${Speech.GEMINI.map(([name, tone]) => opt(`gemini:${name}`, `${name} · ${tone}`)).join("")}</optgroup>`;
  if (system.length) html += `<optgroup label="This computer">${system.map((v) => opt(v.voiceURI, `${v.name} (${v.lang})`)).join("")}</optgroup>`;
  sel.innerHTML = html;
  const saved = store.get("voice", null);
  const has = (v) => [...sel.options].some((o) => o.value === v);
  // Keep the saved voice; otherwise the computer's own default (no download needed).
  sel.value = saved && has(saved) ? saved : (system[0]?.voiceURI ?? sel.options[0]?.value ?? "");
  Speech.prefs.voiceURI = sel.value || null;
}
async function refreshVoices() {
  try { geminiVoices = !!(await api("/api/settings")).speech?.gemini; } catch { /* keep what we had */ }
  fillVoices();
}
fillVoices();
refreshVoices();
if ("speechSynthesis" in window) speechSynthesis.onvoiceschanged = fillVoices;
Speech.onStatus = (text) => Reader.status(text ?? undefined);
$("#p-voice").onchange = (e) => {
  Speech.prefs.voiceURI = e.target.value; store.set("voice", e.target.value);
  if (Speech.engine() === "kokoro" && !store.get("kokoroUsed", false)) {
    toast("The first time, the natural voice downloads once (about 90 MB). After that it works offline.");
    store.set("kokoroUsed", true);
  }
  if (Reader.playing) Reader.play();
};
$("#p-rate").value = String(store.get("rate", 1));
Speech.prefs.rate = +$("#p-rate").value;
$("#p-rate").onchange = (e) => { Speech.prefs.rate = +e.target.value; store.set("rate", +e.target.value); if (Reader.playing) Reader.play(); };
$("#p-style").value = store.get("mathStyle", "clearspeak");
Speech.initSRE($("#p-style").value);
$("#p-style").onchange = (e) => { store.set("mathStyle", e.target.value); Speech.setStyle(e.target.value); if (Reader.playing) Reader.play(); };

/* ======================================================== selection popover */
function expandToMath(range) {
  const startMath = (range.startContainer.parentElement || range.startContainer).closest?.(".katex");
  const endMath = (range.endContainer.parentElement || range.endContainer).closest?.(".katex");
  if (startMath) range.setStartBefore(startMath.closest(".katex-display") || startMath);
  if (endMath) range.setEndAfter(endMath.closest(".katex-display") || endMath);
  return range;
}

/* Selection -> plain text with maths as LaTeX, for sending to the assistant. */
function toLatexText(node) {
  let out = "";
  const walk = (n) => {
    if (n.nodeType === Node.TEXT_NODE) { out += n.nodeValue; return; }
    if (n.nodeType === Node.ELEMENT_NODE && n.classList.contains("katex")) {
      const tex = n.querySelector("annotation")?.textContent || "";
      out += n.closest(".katex-display") ? `\n$$${tex}$$\n` : `$${tex}$`;
      return;
    }
    n.childNodes.forEach(walk);
    if (n.nodeType === Node.ELEMENT_NODE && /^(P|LI|H\d|DIV|TR)$/.test(n.tagName)) out += "\n";
  };
  walk(node);
  return out.replace(/\n{3,}/g, "\n\n").trim();
}

let selRange = null;
document.addEventListener("selectionchange", () => {
  const s = getSelection();
  const article = $("#doc-content");
  if (!s.rangeCount || s.isCollapsed || !article.contains(s.anchorNode)) { $("#sel-pop").hidden = true; selRange = null; return; }
});
$("#doc-content").addEventListener("mouseup", () => setTimeout(() => {
  const s = getSelection();
  if (!s.rangeCount || s.isCollapsed) return;
  selRange = expandToMath(s.getRangeAt(0).cloneRange());
  const r = s.getRangeAt(0).getBoundingClientRect();
  const pop = $("#sel-pop");
  pop.hidden = false;
  const w = pop.offsetWidth;
  pop.style.left = Math.max(8, Math.min(innerWidth - w - 8, r.left + r.width / 2 - w / 2)) + "px";
  pop.style.top = Math.max(8, r.top - pop.offsetHeight - 8) + "px";
}, 0));
$("#sel-pop").addEventListener("mousedown", (e) => e.preventDefault()); // keep the selection
$("#sel-read").onclick = () => {
  if (!selRange) return;
  const frag = document.createElement("div");
  frag.appendChild(selRange.cloneContents());
  $("#sel-pop").hidden = true;
  Reader.speakNode(frag, "Reading selection");
};
$("#sel-ask").onclick = () => {
  if (!selRange) return;
  const frag = document.createElement("div");
  frag.appendChild(selRange.cloneContents());
  state.pendingSelection = toLatexText(frag);
  $("#sel-pop").hidden = true;
  getSelection().removeAllRanges();
  if ($("#layout").classList.contains("no-assistant")) $("#assistant-toggle").click();
  sendMessage("Explain this passage step by step, including what each part of any equations means.");
};

/* ======================================================== study assistant */
function contextDocs() {
  const ready = state.docs.filter((d) => d.status === "ready");
  const picked = ready.filter((d) => state.selected.has(d.id));
  if (picked.length) return picked;
  const cur = ready.find((d) => d.id === state.currentId);
  return cur ? [cur] : [];
}

function renderContextChip() {
  const docs = contextDocs();
  const chip = $("#context-chip");
  if (!docs.length) chip.innerHTML = "No document open — ask general questions, or open a document.";
  else if (docs.length === 1) chip.innerHTML = `Using <b>${escapeHtml(docs[0].name)}</b>${state.selected.size ? "" : " (the open document)"}`;
  else chip.innerHTML = `Using <b>${docs.length} documents</b>: ${docs.map((d) => escapeHtml(d.name)).join(", ")}`;
}

/* Markdown + LaTeX -> safe HTML. Maths is protected from the Markdown parser. */
function renderMarkdown(md) {
  const math = [];
  const protectedMd = md.replace(
    /\$\$[\s\S]+?\$\$|\\\[[\s\S]+?\\\]|\\\([\s\S]+?\\\)|(?<![\\$\w])\$(?![\s$])(?:\\.|[^$\n\\])+?(?<!\s)\$(?!\w)/g,
    (m) => { math.push(m); return `@@MATH${math.length - 1}@@`; });
  let html = marked.parse(protectedMd, { gfm: true, breaks: false });
  html = html.replace(/@@MATH(\d+)@@/g, (_, i) => escapeHtml(math[+i]));
  return DOMPurify.sanitize(html);
}

function addMessage(role, content, { quote } = {}) {
  $("#chat-intro").hidden = true;
  const el = document.createElement("div");
  el.className = `msg ${role}`;
  if (role === "user") {
    if (quote) {
      const q = document.createElement("span");
      q.className = "quote";
      q.textContent = quote.length > 220 ? quote.slice(0, 220) + "…" : quote;
      el.appendChild(q);
      renderMath(q);
    }
    el.appendChild(document.createTextNode(content));
  } else if (role === "assistant") {
    el.innerHTML = `<div class="body"><div class="typing"><i></i><i></i><i></i></div></div>`;
  } else {
    el.textContent = content;
  }
  $("#chat").appendChild(el);
  el.scrollIntoView({ block: "end" });
  return el;
}

function addMessageTools(el, md) {
  const tools = document.createElement("div");
  tools.className = "msg-tools";
  tools.innerHTML = `
    <button data-act="read"><svg viewBox="0 0 24 24"><path d="M4 9v6h4l5 5V4L8 9z"/><path d="M16 9a4 4 0 0 1 0 6"/></svg><span>Read aloud</span></button>
    <button data-act="copy"><svg viewBox="0 0 24 24"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V5a2 2 0 0 1 2-2h8"/></svg><span>Copy</span></button>
    <button data-act="download" aria-haspopup="menu"><svg viewBox="0 0 24 24"><path d="M12 4v11M7 10l5 5 5-5M5 20h14"/></svg><span>Download</span></button>`;
  tools.querySelector('[data-act="read"]').onclick = (e) => {
    const btn = e.currentTarget;
    if (btn.dataset.on) { Reader.stop(); return; }
    btn.dataset.on = "1"; btn.querySelector("span").textContent = "Stop";
    Reader.speakNode(el.querySelector(".body"), "Reading the assistant's answer", () => {
      delete btn.dataset.on; btn.querySelector("span").textContent = "Read aloud";
    });
  };
  tools.querySelector('[data-act="copy"]').onclick = async () => {
    try { await navigator.clipboard.writeText(md); toast("Copied (Markdown with LaTeX)"); } catch { toast("Couldn't copy"); }
  };
  tools.querySelector('[data-act="download"]').onclick = (e) => {
    const title = exportTitle(md);
    const items = [];
    const cards = flashcards(md);
    if (cards.length) items.push([`Flashcards for Anki or Quizlet (${cards.length}, .csv)`, () => download(title, "csv", cardsCsv(cards))]);
    items.push(["Word document (.docx)", () => download(title, "docx", md)]);
    const answers = md.search(ANSWERS_HEADING);
    if (answers > 0) items.push(["Word, questions only (no answers)", () => download(`${title} (questions)`, "docx", md.slice(0, answers).trim())]);
    items.push(["Markdown (.md)", () => download(title, "md", md)]);
    openMenu(e.currentTarget, items);
  };
  el.appendChild(tools);
}

/* ---- downloads: answers and conversations as Word, Markdown or flashcards ---- */
const ANSWERS_HEADING = /^#{1,6}[ \t]*[*_]*(mark scheme|answers|answer key|solutions|worked solutions)\b/im;

/** A file name for an answer: its first heading, or the question it answers. */
function exportTitle(md) {
  const heading = md.match(/^#{1,3}\s+(.+)$/m)?.[1];
  const i = state.chat.findIndex((m) => m.role === "assistant" && m.content === md);
  const asked = state.chat.slice(0, i < 0 ? undefined : i).reverse().find((m) => m.role === "user");
  return (heading || asked?.display || asked?.content || "Study assistant").replace(/[*_`$#]/g, "").replace(/\s+/g, " ").trim().slice(0, 80);
}

/** Flashcards in an answer: rows of any two-column table (Front | Back, Question | Answer, ...). */
function flashcards(md) {
  const cards = [];
  marked.walkTokens(marked.lexer(md), (t) => {
    if (t.type !== "table" || t.header.length !== 2) return;
    for (const row of t.rows) {
      const [front, back] = row.map((c) => cardText(c.text));
      if (front && back) cards.push([front, back]);
    }
  });
  return cards;
}

/** Card text: maths as \( \) and \[ \] (what Anki shows as equations), no Markdown marks. */
function cardText(s) {
  return s
    .replace(/\$\$([\s\S]+?)\$\$/g, (_, m) => `\\[${m.trim()}\\]`)
    .replace(/(?<![\\$\w])\$(?![\s$])((?:\\.|[^$\n\\])+?)(?<!\s)\$(?!\w)/g, (_, m) => `\\(${m}\\)`)
    .replace(/\*\*(.+?)\*\*|__(.+?)__/g, "$1$2")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/<br\s*\/?>/gi, "<br>")
    .trim();
}

const cardsCsv = (cards) => cards.map((row) => row.map((v) => `"${v.replace(/"/g, '""')}"`).join(",")).join("\n") + "\n";

/** The whole conversation as one Markdown document. */
function chatMarkdown() {
  const first = state.chat.find((m) => m.role === "user");
  const title = (first?.display || first?.content || "Conversation").replace(/\s+/g, " ").trim().slice(0, 80);
  const when = new Date().toLocaleDateString([], { day: "numeric", month: "long", year: "numeric" });
  const docs = state.chatDocs?.length ? ` · ${state.chatDocs.join(", ")}` : "";
  const parts = [`# ${title}`, `*Lectern study assistant · ${when}${docs}*`];
  for (const m of state.chat) {
    if (m.role === "user") {
      parts.push("## You");
      if (m.quote) parts.push(m.quote.split("\n").map((l) => "> " + l).join("\n"));
      parts.push(m.display ?? m.content);
    } else if (m.role === "assistant") {
      parts.push("## Study assistant", demoteHeadings(m.content));
    }
  }
  return { title, md: parts.join("\n\n") + "\n" };
}

/** Push an answer's headings two levels down so they sit under "Study assistant". */
function demoteHeadings(md) {
  let fence = false;
  return md.split("\n").map((line) => {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    return !fence && /^#{1,6}\s/.test(line) ? "##" + line : line;
  }).join("\n").replace(/^#{7,}/gm, "######");
}

async function download(title, format, content) {
  toast(format === "docx" ? "Making the Word document…" : "Preparing the download…", 2500);
  try {
    const { url } = await api("/api/export", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title, format, content }),
    });
    const a = document.createElement("a");
    a.href = url;
    document.body.appendChild(a); a.click(); a.remove();
    if (state.desktop) toast("Saved to your Downloads folder");
  } catch (e) { toast("Couldn't make the download: " + e.message, 6000); }
}

/** A small menu under a button: items are [label, action]. */
function openMenu(button, items) {
  document.querySelector(".menu")?.remove();
  const menu = document.createElement("div");
  menu.className = "menu"; menu.setAttribute("role", "menu");
  for (const [label, act] of items) {
    const b = document.createElement("button");
    b.type = "button"; b.setAttribute("role", "menuitem"); b.textContent = label;
    b.onclick = () => { close(); act(); };
    menu.appendChild(b);
  }
  document.body.appendChild(menu);
  const r = button.getBoundingClientRect();
  const w = menu.offsetWidth, h = menu.offsetHeight;
  menu.style.left = Math.max(8, Math.min(r.left, innerWidth - w - 8)) + "px";
  menu.style.top = (r.bottom + h + 8 > innerHeight ? r.top - h - 4 : r.bottom + 4) + "px";
  menu.querySelector("button").focus();
  const away = (e) => { if (!menu.contains(e.target)) close(); };
  const keys = (e) => {
    if (e.key === "Escape") { close(); button.focus(); }
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const all = [...menu.children], i = all.indexOf(document.activeElement);
      all[(i + (e.key === "ArrowDown" ? 1 : all.length - 1)) % all.length].focus();
    }
  };
  function close() { menu.remove(); document.removeEventListener("pointerdown", away, true); document.removeEventListener("keydown", keys, true); }
  document.addEventListener("pointerdown", away, true);
  document.addEventListener("keydown", keys, true);
}

$("#export-chat").onclick = (e) => {
  if (!state.chat.some((m) => m.role === "assistant")) return toast("Ask the assistant something first.");
  const { title, md } = chatMarkdown();
  const cards = state.chat.filter((m) => m.role === "assistant").flatMap((m) => flashcards(m.content));
  const items = [
    ["Word document (.docx)", () => download(title, "docx", md)],
    ["Markdown (.md)", () => download(title, "md", md)],
  ];
  if (cards.length) items.unshift([`All flashcards for Anki or Quizlet (${cards.length}, .csv)`, () => download(`${title} (flashcards)`, "csv", cardsCsv(cards))]);
  openMenu(e.currentTarget, items);
};

async function sendMessage(text) {
  text = text.trim();
  if (state.busy || (!text && !state.pendingSelection)) return;
  if (!state.ai) return openSettings();
  const docs = contextDocs();
  const selection = state.pendingSelection;
  state.pendingSelection = null;
  $("#selection-chip").hidden = true;
  const question = text || "Explain this passage step by step.";
  const content = selection
    ? `About this passage from the document${docs.length === 1 ? ` "${docs[0].name}"` : ""}:\n\n${selection.split("\n").map((l) => "> " + l).join("\n")}\n\n${question}`
    : question;
  closeHistory();
  addMessage("user", question, { quote: selection });
  state.chat.push({ role: "user", content, display: question, ...(selection ? { quote: selection } : {}) });

  const el = addMessage("assistant");
  const body = el.querySelector(".body");
  state.busy = true; $("#send").disabled = true;
  let md = "", scheduled = false;
  const paint = () => {
    scheduled = false;
    body.innerHTML = renderMarkdown(md);
    renderMath(body);
    const chat = $("#chat");
    if (chat.scrollHeight - chat.scrollTop - chat.clientHeight < 160) chat.scrollTop = chat.scrollHeight;
  };
  try {
    const res = await fetch("/api/chat", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ doc_ids: docs.map((d) => d.id), messages: state.chat.map(({ role, content }) => ({ role, content })) }),
    });
    if (!res.ok) throw new Error((await res.json().catch(() => ({}))).detail || res.statusText);
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      let idx;
      while ((idx = buf.indexOf("\n\n")) >= 0) {
        const line = buf.slice(0, idx); buf = buf.slice(idx + 2);
        if (!line.startsWith("data: ")) continue;
        const ev = JSON.parse(line.slice(6));
        if (ev.type === "text") { md += ev.text; if (!scheduled) { scheduled = true; requestAnimationFrame(paint); } }
        else if (ev.type === "error") throw new Error(ev.message);
      }
    }
    paint();
    if (!md) throw new Error("No answer came back. Try again.");
    state.chat.push({ role: "assistant", content: md });
    addMessageTools(el, md);
  } catch (e) {
    if (md) { paint(); state.chat.push({ role: "assistant", content: md }); }
    else { el.remove(); state.chat.pop(); }
    addMessage("error", e.message);
  } finally {
    state.busy = false; $("#send").disabled = false;
    saveChat(docs);
  }
}

/* ---- conversation history (saved on the Lectern server) ---- */
async function saveChat(docs) {
  if (!state.chat.length) return;
  state.chatId ??= crypto.randomUUID().replaceAll("-", "");
  state.chatDocs = [...new Set([...(state.chatDocs || []), ...docs.map((d) => d.name)])];
  const first = state.chat.find((m) => m.role === "user");
  const title = (first?.display || first?.content || "Conversation").replace(/\s+/g, " ").trim();
  try {
    await api(`/api/chats/${state.chatId}`, {
      method: "PUT", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title, docs: state.chatDocs, messages: state.chat }),
    });
  } catch { /* the conversation still works; it just isn't saved */ }
}

function clearChat() {
  state.chat = []; state.chatId = null; state.chatDocs = [];
  $("#chat").querySelectorAll(".msg").forEach((m) => m.remove());
  $("#chat-intro").hidden = false;
}

function showChat(chat) {
  clearChat();
  state.chatId = chat.id; state.chatDocs = chat.docs || [];
  for (const m of chat.messages) {
    if (m.role === "user") addMessage("user", m.display ?? m.content, { quote: m.quote });
    else if (m.role === "assistant") {
      const el = addMessage("assistant");
      const body = el.querySelector(".body");
      body.innerHTML = renderMarkdown(m.content);
      renderMath(body);
      addMessageTools(el, m.content);
    }
    state.chat.push(m);
  }
  $("#chat").scrollTop = $("#chat").scrollHeight;
}

const whenText = (secs) => {
  const d = new Date(secs * 1000), now = new Date();
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === now.toDateString()) return `Today ${time}`;
  if (d.toDateString() === new Date(now - 864e5).toDateString()) return `Yesterday ${time}`;
  return d.toLocaleDateString([], { day: "numeric", month: "short", ...(d.getFullYear() !== now.getFullYear() ? { year: "numeric" } : {}) });
};

async function openHistory() {
  const list = $("#history-list");
  list.innerHTML = `<li class="history-empty">Loading…</li>`;
  $("#history").hidden = false; $("#chat").hidden = true;
  $("#chat-history").setAttribute("aria-expanded", "true");
  let chats = [];
  try { chats = await api("/api/chats"); } catch (e) { list.innerHTML = `<li class="history-empty">${escapeHtml(e.message)}</li>`; return; }
  if (!chats.length) { list.innerHTML = `<li class="history-empty">No saved conversations yet. They're saved here as you chat.</li>`; return; }
  list.innerHTML = chats.map((c) => `
    <li class="history-item${c.id === state.chatId ? " current" : ""}" data-id="${c.id}">
      <button class="history-open" data-id="${c.id}">
        <span class="history-name">${escapeHtml(c.title)}</span>
        <span class="history-meta">${escapeHtml(whenText(c.updated))} · ${Math.ceil(c.count / 2)} ${c.count > 2 ? "questions" : "question"}${c.docs.length ? " · " + escapeHtml(c.docs.join(", ")) : ""}</span>
      </button>
      <button class="history-delete" data-id="${c.id}" aria-label="Delete this conversation" title="Delete">×</button>
    </li>`).join("");
}
function closeHistory() {
  $("#history").hidden = true; $("#chat").hidden = false;
  $("#chat-history").setAttribute("aria-expanded", "false");
}
$("#chat-history").onclick = () => ($("#history").hidden ? openHistory() : closeHistory());
$("#history-list").onclick = async (e) => {
  const del = e.target.closest(".history-delete");
  const open = e.target.closest(".history-open");
  if (del) {
    if (!(await confirmDialog("Delete this conversation?", "It will be removed from your history. This can't be undone.", "Delete"))) return;
    try { await api(`/api/chats/${del.dataset.id}`, { method: "DELETE" }); } catch (err) { return toast(err.message); }
    if (del.dataset.id === state.chatId) state.chatId = null; // keep it on screen; a new question starts a new saved chat
    openHistory();
  } else if (open) {
    if (state.busy) return toast("Wait for the current answer to finish.");
    try { showChat(await api(`/api/chats/${open.dataset.id}`)); } catch (err) { return toast(err.message); }
    closeHistory();
  }
};

$("#composer").onsubmit = (e) => { e.preventDefault(); const t = $("#prompt").value; $("#prompt").value = ""; autoGrow(); sendMessage(t); };
const autoGrow = () => { const t = $("#prompt"); t.style.height = "auto"; t.style.height = Math.min(160, t.scrollHeight) + "px"; };
$("#prompt").addEventListener("input", autoGrow);
$("#prompt").addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); $("#composer").requestSubmit(); } });
$("#quick").onclick = (e) => { if (e.target.dataset.prompt) sendMessage(e.target.dataset.prompt); };
$("#new-chat").onclick = () => {
  if (state.busy) return;
  clearChat();
  closeHistory();
};
$("#selection-clear").onclick = () => { state.pendingSelection = null; $("#selection-chip").hidden = true; };

/* ======================================================== account (browser version) */
state.user = null;
async function loadAccount() {
  try {
    const s = await api("/api/auth/state");
    if (s.mode !== "accounts" || !s.user) return;
    state.user = s.user;
    $("#account-btn").hidden = false;
    $("#account-btn").title = `Account (${s.user.username})`;
  } catch { /* single library */ }
}
loadAccount();

async function fillUsers() {
  const list = $("#user-list");
  let users = [];
  try { users = await api("/api/users"); } catch (e) { list.innerHTML = `<li>${escapeHtml(e.message)}</li>`; return; }
  list.innerHTML = users.map((u) => `
    <li data-id="${u.id}">
      <span class="who">${escapeHtml(u.username)} ${u.admin ? '<span class="badge">admin</span>' : ""}${u.id === state.user.id ? ' <span class="badge">(you)</span>' : ""}</span>
      <button type="button" class="btn btn-ghost btn-sm" data-act="reset">New password</button>
      ${u.id === state.user.id ? "" : '<button type="button" class="btn btn-ghost btn-sm" data-act="remove">Remove</button>'}
    </li>`).join("");
}

$("#account-btn").onclick = () => {
  $("#account-name").textContent = state.user.username;
  $("#account-admin").hidden = !state.user.admin;
  $("#users-section").hidden = !state.user.admin;
  $("#pw-error").hidden = $("#nu-error").hidden = true;
  $("#password-form").reset(); $("#add-user-form").reset();
  if (state.user.admin) fillUsers();
  $("#account").showModal();
};
$("#account-close").onclick = () => $("#account").close();
$("#sign-out").onclick = async () => {
  try { await fetch("/api/auth/logout", { method: "POST" }); } finally { location.reload(); }
};
$("#password-form").onsubmit = async (e) => {
  e.preventDefault();
  $("#pw-error").hidden = true;
  try {
    await api("/api/auth/password", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ current: $("#pw-current").value, password: $("#pw-new").value }) });
    e.target.reset();
    toast("Password changed. Other devices have been signed out.");
  } catch (err) { $("#pw-error").textContent = err.message; $("#pw-error").hidden = false; }
};
$("#add-user-form").onsubmit = async (e) => {
  e.preventDefault();
  $("#nu-error").hidden = true;
  try {
    const u = await api("/api/users", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ username: $("#nu-name").value, password: $("#nu-password").value, admin: $("#nu-admin").checked }) });
    e.target.reset();
    toast(`Added ${u.username}. They can sign in now.`);
    fillUsers();
  } catch (err) { $("#nu-error").textContent = err.message; $("#nu-error").hidden = false; }
};
$("#user-list").onclick = async (e) => {
  const btn = e.target.closest("button[data-act]");
  if (!btn) return;
  const li = btn.closest("li"), id = li.dataset.id, name = li.querySelector(".who").firstChild.textContent.trim();
  if (btn.dataset.act === "remove") {
    $("#account").close();
    const ok = await confirmDialog(`Remove ${name}?`, "Their account, documents and conversations are deleted. This can't be undone.", "Remove");
    $("#account").showModal();
    if (!ok) return;
    try { await api(`/api/users/${id}`, { method: "DELETE" }); toast(`Removed ${name}.`); fillUsers(); } catch (err) { toast(err.message); }
  } else {
    const pw = prompt(`New password for ${name} (at least 8 characters):`);
    if (pw === null) return;
    try {
      await api(`/api/users/${id}/password`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password: pw }) });
      toast(`Password changed for ${name}. They've been signed out everywhere.`);
    } catch (err) { toast(err.message); }
  }
};

/* ======================================================== settings */
const ai = { providers: [], active: null, models: {} };
function setAI(status) {
  state.ai = !!status.ai;
  $("#ai-locked").hidden = state.ai;
  $("#ai-state").textContent = state.ai ? `In use: ${status.provider_label} · ${status.model}` : "No AI service connected yet.";
}
const currentProvider = () => ai.providers.find((p) => p.id === $("#ai-provider").value);
function formBody() {
  const sel = $("#ai-model").value;
  return {
    provider: $("#ai-provider").value,
    api_key: $("#api-key").value.trim() || null,
    base_url: $("#ai-base-url").value.trim() || null,
    model: (sel === "__other" ? $("#ai-model-other").value.trim() : sel) || null,
  };
}
const PRICE_GROUPS = { free: "Free", paid: "Paid", unknown: "Price not listed" };
function fillModels(list, chosen) {
  const sel = $("#ai-model");
  sel.innerHTML = "";
  const freeOnly = $("#free-only").checked;
  const shown = freeOnly ? list.filter((m) => m.price === "free") : list;
  const groups = {};
  for (const m of shown) {
    const tags = [m.price === "free" && "free", m.vision === true && "reads images", m.vision === false && "text only"].filter(Boolean);
    const g = groups[m.price] || (groups[m.price] = sel.appendChild(Object.assign(document.createElement("optgroup"), { label: PRICE_GROUPS[m.price] })));
    g.appendChild(new Option(tags.length ? `${m.name} (${tags.join(", ")})` : m.name, m.id));
  }
  if (chosen && !shown.some((m) => m.id === chosen)) sel.add(new Option(chosen, chosen), 0);
  const nFree = list.filter((m) => m.price === "free").length;
  $("#free-count").textContent = list.length ? `(${nFree} of ${list.length})` : "";
  list = shown;
  sel.add(new Option("Other (type a name)…", "__other"));
  sel.value = chosen || (list[0] ? list[0].id : "__other");
  onModelChange();
}
function onModelChange() {
  const p = currentProvider(); const id = $("#ai-model").value;
  $("#ai-model-other").hidden = id !== "__other";
  const m = (ai.models[p.id] || []).find((x) => x.id === id);
  const cost = !m ? ""
    : m.price === "free" ? (p.id === "gemini" ? "Free on Google's free tier, with daily limits. " : "Free to use, with rate limits. ")
    : m.price === "paid" ? "Paid: charged per use. "
    : "This service doesn't say whether this model is free. ";
  const vision = p.id === "anthropic" ? ""
    : m && m.vision === false ? "This model can't read images, so it can chat but can't fix equations in PDFs."
    : "To fix equations in PDFs, choose a model that reads images.";
  $("#model-help").textContent = cost + vision;
}
function showProvider() {
  const p = currentProvider();
  $("#settings-error").hidden = true;
  $("#provider-note").innerHTML = escapeHtml(p.note) + (p.key_url ? ` <a href="${p.key_url}" target="_blank" rel="noopener">Get a key</a>.` : "");
  $("#base-url-row").hidden = !p.needs_base_url;
  $("#ai-base-url").value = p.base_url || "";
  $("#api-key").value = "";
  $("#api-key").placeholder = p.has_key ? "Saved. Leave blank to keep it." : "Paste your key";
  if (ai.models[p.id]) fillModels(ai.models[p.id], p.model);
  else {
    fillModels([], p.model);
    if (!p.model) { $("#ai-model").innerHTML = ""; $("#ai-model").add(new Option("Load the list first", "")); $("#ai-model").add(new Option("Other (type a name)…", "__other")); }
    if (p.has_key && (!p.needs_base_url || p.base_url)) loadModels(true);
  }
}
async function loadModels(quiet) {
  const p = currentProvider(); const btn = $("#load-models");
  btn.disabled = true; btn.textContent = "Loading…";
  try {
    const r = await api("/api/settings/models", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(formBody()) });
    ai.models[p.id] = r.models;
    if (currentProvider() === p) fillModels(r.models, $("#ai-model").value && $("#ai-model").value !== "__other" ? $("#ai-model").value : p.model);
  } catch (err) {
    if (!quiet) { $("#settings-error").textContent = err.message; $("#settings-error").hidden = false; }
  } finally { btn.disabled = false; btn.textContent = "Load models"; }
}
async function openSettings() {
  $("#settings-error").hidden = true;
  try {
    const s = await api("/api/settings");
    ai.providers = s.providers; ai.active = s.active;
    $("#app-update").hidden = !s.app;
    if (s.app) $("#app-version").textContent = s.app.version;
  } catch (e) { return toast(e.message); }
  const sel = $("#ai-provider");
  sel.innerHTML = "";
  const hasFree = { gemini: " · free tier", openrouter: " · free models" };
  for (const p of ai.providers) sel.add(new Option(p.label + (hasFree[p.id] || "") + (p.ready ? " ✓" : ""), p.id));
  sel.value = ai.active || "anthropic";
  showProvider();
  $("#settings").showModal();
}
$("#ai-provider").onchange = showProvider;
$("#ai-model").onchange = onModelChange;
$("#free-only").onchange = () => { const p = currentProvider(); fillModels(ai.models[p.id] || [], $("#ai-model").value !== "__other" ? $("#ai-model").value : p.model); };
$("#load-models").onclick = () => loadModels(false);
$("#check-updates").onclick = async () => {
  const btn = $("#check-updates");
  btn.disabled = true; btn.textContent = "Checking…";
  try {
    // The app answers in its own window: install the update, or "you have the latest version".
    await api("/api/update", { method: "POST" });
  } catch (e) { toast(e.message); }
  setTimeout(() => { btn.disabled = false; btn.textContent = "Check for updates"; }, 3000);
};
$("#api-key").onchange = () => { if ($("#api-key").value.trim()) loadModels(true); };
$("#settings-btn").onclick = $("#ai-locked-btn").onclick = openSettings;
$("#settings-save").onclick = async (e) => {
  e.preventDefault();
  const btn = $("#settings-save");
  btn.disabled = true; btn.textContent = "Checking…";
  try {
    const s = await api("/api/settings", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(formBody()) });
    setAI(s);
    $("#settings").close();
    refreshVoices();
    toast(`Connected to ${s.provider_label}. The study assistant is ready.`);
    if (state.currentId) openDoc(state.currentId, { keepScroll: true });
  } catch (err) {
    $("#settings-error").textContent = err.message; $("#settings-error").hidden = false;
  } finally { btn.disabled = false; btn.textContent = "Save and use"; }
};

/* ======================================================== start */
(async () => {
  applyPrefs();
  try {
    const s = await api("/api/status");
    state.desktop = !!s.desktop;
    setAI(s);
    await refreshDocs();
    const wanted = new URLSearchParams(location.search).get("doc") || store.get("lastDoc", null);
    if (wanted && state.docs.some((d) => d.id === wanted)) openDoc(wanted);
  } catch (e) { toast("Couldn't reach the Lectern server: " + e.message, 8000); }
})();
window.addEventListener("beforeunload", () => Speech.cancel());
