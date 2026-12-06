/* Read-aloud engine: turns rendered text + KaTeX maths into speech.
 *
 * Maths is spoken with Speech Rule Engine (SRE), which reads the MathML that
 * KaTeX produces, e.g. \frac{a}{b} -> "a over b" (Natural) or
 * "StartFraction a Over b EndFraction" (Precise).
 */
const Speech = (() => {
  const synth = window.speechSynthesis;
  let sreReady = null;
  let sreStyle = "clearspeak";
  const mathCache = new Map();

  function initSRE(style) {
    sreStyle = style;
    mathCache.clear();
    sreReady = (async () => {
      try {
        await SRE.setupEngine({
          locale: "en",
          domain: style,
          style: style === "mathspeak" ? "brief" : "default",
          modality: "speech",
          json: "/static/vendor/sre/mathmaps",
        });
        await SRE.engineReady();
        return true;
      } catch (e) {
        console.warn("Speech Rule Engine unavailable, using simple maths reading", e);
        return false;
      }
    })();
    return sreReady;
  }

  /* Fallback when SRE can't run: read the LaTeX with common commands spelled out. */
  function latexToWords(tex) {
    const words = {
      "\\frac": " fraction ", "\\sqrt": " square root of ", "\\sum": " sum ", "\\int": " integral ",
      "\\infty": " infinity ", "\\pi": " pi ", "\\theta": " theta ", "\\alpha": " alpha ", "\\beta": " beta ",
      "\\gamma": " gamma ", "\\delta": " delta ", "\\lambda": " lambda ", "\\mu": " mu ", "\\sigma": " sigma ",
      "\\leq": " less than or equal to ", "\\geq": " greater than or equal to ", "\\neq": " not equal to ",
      "\\times": " times ", "\\cdot": " times ", "\\pm": " plus or minus ", "\\to": " to ", "\\lim": " limit ",
      "^2": " squared ", "^3": " cubed ", "^": " to the power ", "_": " sub ", "=": " equals ", "+": " plus ",
      "-": " minus ", "<": " less than ", ">": " greater than ",
    };
    let s = tex;
    for (const [k, v] of Object.entries(words)) s = s.split(k).join(v);
    return s.replace(/\\[a-zA-Z]+/g, " ").replace(/[{}\\]/g, " ").replace(/\s+/g, " ").trim();
  }

  const MATHML_NS = "http://www.w3.org/1998/Math/MathML";
  const TOKENS = new Set(["mi", "mn", "mo", "mtext", "ms", "annotation"]);
  const GREEK_CAPS = { "Γ": "Gamma", "Δ": "Delta", "Θ": "Theta", "Λ": "Lambda", "Ξ": "Xi", "Π": "Pi",
    "Σ": "Sigma", "Υ": "Upsilon", "Φ": "Phi", "Ψ": "Psi", "Ω": "Omega" };
  const wrapMath = (nodes) => {
    const m = document.createElementNS(MATHML_NS, "math");
    nodes.forEach((n) => m.appendChild(n.cloneNode(true)));
    return m.outerHTML;
  };

  function mathmlToSpeech(math) {
    const clone = math.cloneNode(true);
    clone.querySelectorAll("annotation").forEach((a) => {
      const sem = a.parentElement; // <semantics><mrow>…</mrow><annotation/></semantics>
      a.remove();
      if (sem?.localName === "semantics") sem.replaceWith(...sem.childNodes);
    });
    // KaTeX marks upright letters (\Delta, \mathrm{d}) as "normal"; SRE would say "normal".
    clone.querySelectorAll("[mathvariant='normal']").forEach((n) => n.removeAttribute("mathvariant"));
    // SRE rejects stray text between elements; text only belongs inside token elements.
    const walker = document.createTreeWalker(clone, NodeFilter.SHOW_TEXT);
    const stray = [];
    while (walker.nextNode()) if (!TOKENS.has(walker.currentNode.parentNode.localName)) stray.push(walker.currentNode);
    stray.forEach((t) => t.remove());
    // Capital Greek letters: SRE reads U+0394 as "triangle"; say the letter name instead.
    clone.querySelectorAll("mi").forEach((mi) => {
      const name = GREEK_CAPS[mi.textContent.trim()];
      if (!name) return;
      const word = document.createElementNS(MATHML_NS, "mtext");
      word.textContent = "capital " + name;
      mi.replaceWith(word);
    });

    // Equation / align environments become tables: speak them line by line.
    const table = clone.querySelector("mtable");
    if (table) {
      // Anything beside the table (e.g. "x =" before a cases block) is spoken around it.
      let root = clone;
      while (root.children.length === 1 && root.firstElementChild !== table) root = root.firstElementChild;
      const kids = [...root.children];
      const at = kids.findIndex((k) => k === table || k.contains(table));
      const before = at > 0 ? kids.slice(0, at) : [];
      const after = at >= 0 ? kids.slice(at + 1) : [];
      // Cells starting with a relation (align's "&= ...") continue the line; other cells
      // (e.g. the condition in a cases block) get a pause before them.
      const lines = [...table.querySelectorAll(":scope > mtr, :scope > mlabeledtr")].map((row) => {
        const cells = [...row.children].filter((c, i) => !(row.localName === "mlabeledtr" && i === 0));
        const groups = [];
        for (const c of cells) {
          const nodes = [...c.childNodes];
          if (!c.textContent.trim()) continue;
          const startsWithRelation = /^[=<>≤≥≠≈≡∼→⇒⇔∈⊂⊆]/.test(c.textContent.trim());
          if (groups.length && startsWithRelation) groups[groups.length - 1].push(...nodes);
          else groups.push(nodes);
        }
        return groups.map((g) => SRE.toSpeech(wrapMath(g))).join(", ");
      }).filter(Boolean);
      const pre = before.length ? SRE.toSpeech(wrapMath(before)) + ", " : "";
      const post = after.length ? ", " + SRE.toSpeech(wrapMath(after)) : "";
      if (lines.length) return pre + lines.join(". ") + post;
    }
    return SRE.toSpeech(clone.outerHTML);
  }

  async function mathElToSpeech(katexEl) {
    const tex = katexEl.querySelector("annotation")?.textContent || "";
    const key = sreStyle + "|" + tex;
    if (mathCache.has(key)) return mathCache.get(key);
    let spoken = "";
    const ok = await (sreReady || initSRE(sreStyle));
    const math = katexEl.querySelector("math");
    if (ok && math) {
      try { spoken = mathmlToSpeech(math); } catch (e) { /* fall through */ }
    }
    if (!spoken) spoken = latexToWords(tex);
    mathCache.set(key, spoken);
    return spoken;
  }

  /* Voices skip dashes, so say "minus" where a dash in ordinary text is a minus sign:
   * "-2.5", "y = -x2", "(3 – x)", "add –" at the end of a line. Hyphens inside words
   * ("p-value") and ranges of numbers ("pages 4–6") are left alone. */
  const ONE = String.raw`(?:\d+(?:\.\d+)?|[A-Za-z]\d*\b|[A-Za-z]?[()])`; // a number, a one-letter symbol or a bracket
  function saySigns(s) {
    return s
      // A true minus sign is always "minus".
      .replace(/\s*−\s*/g, " minus ")
      // A dash stuck to a number or symbol, after a space, "(", "=" etc.: "-2.5", "= -x2".
      .replace(/(^|[\s(=,:;/])[-–](?=\.?\d|[A-Za-z]\d*\b)/g, "$1minus ")
      // A spaced dash between numbers or symbols: "3 – x", "x - y" (but not "4 – 6").
      .replace(new RegExp(String.raw`(^|[\s(=])(${ONE})\s+([-–])\s+(?=(${ONE}))`, "g"), (all, pre, left, dash, right) =>
        dash === "–" && /^\d/.test(left) && /^\d/.test(right) ? all : `${pre}${left} minus `)
      // A dash on its own at the end: "For the other case add –".
      .replace(/(\S)\s+[-–]\s*(?=$|[.;:])/g, "$1 minus");
  }

  /* Build the text to speak for a DOM node, replacing maths with words. */
  async function nodeToText(node) {
    let out = "";
    const walk = async (n) => {
      if (n.nodeType === Node.TEXT_NODE) { out += saySigns(n.nodeValue); return; }
      if (n.nodeType !== Node.ELEMENT_NODE && n.nodeType !== Node.DOCUMENT_FRAGMENT_NODE) return;
      if (n.nodeType === Node.ELEMENT_NODE) {
        if (n.classList.contains("katex")) { out += " " + (await mathElToSpeech(n)) + " "; return; }
        if (n.classList.contains("page-marker") || n.classList.contains("msg-tools")) return;
        if (n.tagName === "IMG") { if (n.alt) out += ` Image: ${n.alt}. `; return; }
        if (n.tagName === "BR") { out += " "; return; }
      }
      for (const c of n.childNodes) await walk(c);
      if (n.nodeType === Node.ELEMENT_NODE && /^(P|LI|H\d|TD|TH|DIV|TR)$/.test(n.tagName)) out += ". ";
    };
    await walk(node);
    return out.replace(/\s+([.,;:!?])/g, "$1").replace(/(\.\s*){2,}/g, ". ").replace(/\s+/g, " ").trim();
  }

  /* Chrome stops long utterances after ~15 s, so speak in sentence-sized pieces. */
  function chunk(text, max = 220) {
    const sentences = text.match(/[^.!?]+[.!?]+["')\]]*\s*|[^.!?]+$/g) || [text];
    const out = [];
    let cur = "";
    for (const s of sentences) {
      if ((cur + s).length > max && cur) { out.push(cur.trim()); cur = ""; }
      if (s.length > max) {
        const words = s.split(" ");
        for (const w of words) {
          if ((cur + " " + w).length > max && cur) { out.push(cur.trim()); cur = ""; }
          cur += " " + w;
        }
      } else cur += s;
    }
    if (cur.trim()) out.push(cur.trim());
    return out;
  }

  let generation = 0;
  const prefs = { rate: 1, voiceURI: null };
  let onStatus = () => {};

  /* ---- voices -------------------------------------------------------- */
  /* The voice setting is a computer voice's URI, "kokoro:<id>" (offline natural voice)
   * or "gemini:<name>" (Gemini voice, made on the Lectern server). */
  const KOKORO = [
    ["bf_emma", "Emma", "British"], ["bf_isabella", "Isabella", "British"], ["bf_alice", "Alice", "British"],
    ["bf_lily", "Lily", "British"], ["bm_george", "George", "British"], ["bm_fable", "Fable", "British"],
    ["bm_lewis", "Lewis", "British"], ["bm_daniel", "Daniel", "British"],
    ["af_heart", "Heart", "American"], ["af_bella", "Bella", "American"], ["af_nicole", "Nicole", "American"],
    ["af_sarah", "Sarah", "American"], ["am_michael", "Michael", "American"], ["am_fenrir", "Fenrir", "American"],
    ["am_puck", "Puck", "American"],
  ];
  const GEMINI = [
    ["Kore", "firm"], ["Charon", "informative"], ["Puck", "upbeat"], ["Zephyr", "bright"], ["Aoede", "breezy"],
    ["Fenrir", "excitable"], ["Leda", "youthful"], ["Orus", "firm"], ["Callirrhoe", "easy-going"], ["Autonoe", "bright"],
    ["Enceladus", "breathy"], ["Iapetus", "clear"], ["Umbriel", "easy-going"], ["Algieba", "smooth"], ["Despina", "smooth"],
    ["Erinome", "clear"], ["Algenib", "gravelly"], ["Rasalgethi", "informative"], ["Laomedeia", "upbeat"], ["Achernar", "soft"],
    ["Alnilam", "firm"], ["Schedar", "even"], ["Gacrux", "mature"], ["Pulcherrima", "forward"], ["Achird", "friendly"],
    ["Zubenelgenubi", "casual"], ["Vindemiatrix", "gentle"], ["Sadachbia", "lively"], ["Sadaltager", "knowledgeable"], ["Sulafat", "warm"],
  ];

  function voices() {
    const all = synth ? synth.getVoices() : [];
    const en = all.filter((v) => v.lang?.toLowerCase().startsWith("en"));
    return (en.length ? en : all).sort((a, b) => (b.localService - a.localService) || a.name.localeCompare(b.name));
  }

  function engine(v = prefs.voiceURI || "") {
    return v.startsWith("kokoro:") ? "kokoro" : v.startsWith("gemini:") ? "gemini" : "system";
  }

  /* ---- computer voices ----------------------------------------------- */
  function speakSystem(text) {
    const gen = generation;
    const parts = chunk(text);
    const voice = synth.getVoices().find((v) => v.voiceURI === prefs.voiceURI);
    return new Promise((resolve) => {
      let i = 0;
      const next = () => {
        if (gen !== generation) return resolve(false);
        if (i >= parts.length) return resolve(true);
        const u = new SpeechSynthesisUtterance(parts[i++]);
        u.rate = prefs.rate;
        if (voice) { u.voice = voice; u.lang = voice.lang; } else u.lang = "en-GB";
        u.onend = next;
        u.onerror = (e) => {
          if (e.error === "interrupted" || e.error === "canceled") resolve(false);
          else next();
        };
        synth.speak(u);
      };
      next();
    });
  }

  /* ---- audio voices (offline natural, Gemini) ------------------------ */
  /* Offline natural voices run in a background worker; the model downloads once. */
  let worker = null, jobs = 0;
  const waiting = new Map();
  function kokoro(text, voice) {
    if (!worker) {
      worker = new Worker("/static/kokoro-worker.js", { type: "module" });
      worker.onmessage = ({ data }) => {
        if (data.type === "progress") {
          onStatus(`Downloading the natural voice (once): ${Math.round(100 * data.loaded / data.total)}%`);
          return;
        }
        if (data.type === "ready") { onStatus(null); return; }
        const job = waiting.get(data.id);
        if (!job) return;
        waiting.delete(data.id);
        if (data.type === "error") job.reject(new Error(`The natural voice couldn't start: ${data.message}`));
        else job.resolve(wavBlob(data.pcm, data.rate));
      };
      worker.onerror = (e) => {
        for (const job of waiting.values()) job.reject(new Error("The natural voice couldn't start. Check your internet connection for the first download."));
        waiting.clear();
        worker = null;
        e.preventDefault?.();
      };
    }
    const id = ++jobs;
    return new Promise((resolve, reject) => {
      waiting.set(id, { resolve, reject });
      worker.postMessage({ id, text, voice });
    });
  }

  /* Float samples -> 16-bit WAV. */
  function wavBlob(samples, rate) {
    const buf = new ArrayBuffer(44 + samples.length * 2), v = new DataView(buf);
    const str = (o, s) => [...s].forEach((c, i) => v.setUint8(o + i, c.charCodeAt(0)));
    str(0, "RIFF"); v.setUint32(4, 36 + samples.length * 2, true); str(8, "WAVEfmt ");
    v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, 1, true);
    v.setUint32(24, rate, true); v.setUint32(28, rate * 2, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
    str(36, "data"); v.setUint32(40, samples.length * 2, true);
    for (let i = 0; i < samples.length; i++) v.setInt16(44 + i * 2, Math.max(-1, Math.min(1, samples[i])) * 0x7fff, true);
    return new Blob([buf], { type: "audio/wav" });
  }

  async function gemini(text, voice) {
    const res = await fetch("/api/tts", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text, voice }) });
    if (!res.ok) {
      let msg = res.statusText;
      try { msg = (await res.json()).detail || msg; } catch { /* not JSON */ }
      throw new Error(msg);
    }
    return res.blob();
  }

  /* Audio for a passage in the current voice. Recent clips are kept, so going back
   * (or reading ahead) doesn't make them again. */
  const clips = new Map();
  function clip(text, voiceURI = prefs.voiceURI) {
    const key = voiceURI + "\n" + text;
    if (!clips.has(key)) {
      const [kind, name] = [engine(voiceURI), voiceURI.slice(voiceURI.indexOf(":") + 1)];
      const p = (kind === "kokoro" ? kokoro(text, name) : gemini(text, name));
      p.catch(() => clips.delete(key));
      clips.set(key, p);
      while (clips.size > 60) clips.delete(clips.keys().next().value);
    }
    return clips.get(key);
  }
  /* Start making a passage's audio before it's needed. */
  function prefetch(text) {
    if (engine() === "system" || !text) return;
    clip(audioParts(text)[0]).catch(() => {});
  }
  /* Gemini's free tier allows few requests, so it gets long passages; the offline voice
   * works best a sentence or two at a time. */
  const audioParts = (text) => chunk(text, engine() === "gemini" ? 1500 : 280);

  /* One <audio> element, unlocked by the click that starts reading (some browsers only
   * play sound started by a click). */
  const SILENCE = "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YQIAAAAAAA==";
  let player = null, stopPlaying = null;
  function unlock() {
    if (player) return;
    player = new Audio();
    player.src = SILENCE;
    player.play().catch(() => {});
  }

  /* Play a clip; `from` is where to start (0-1). Resolves true when it ends. */
  function playClip(blob, { from = 0, onTime } = {}) {
    unlock();
    stopPlaying?.();
    const gen = generation;
    return new Promise((resolve) => {
      const url = URL.createObjectURL(blob);
      const done = (ok) => {
        player.ontimeupdate = player.onended = player.onerror = player.onloadedmetadata = null;
        URL.revokeObjectURL(url);
        stopPlaying = null;
        resolve(ok);
      };
      stopPlaying = () => { player.pause(); done(false); };
      player.onloadedmetadata = () => {
        if (from > 0 && isFinite(player.duration)) player.currentTime = from * player.duration;
      };
      player.ontimeupdate = () => { if (onTime && player.duration) onTime(player.currentTime / player.duration); };
      player.onended = () => done(gen === generation);
      player.onerror = () => done(gen === generation);
      player.src = url;
      player.defaultPlaybackRate = player.playbackRate = prefs.rate;
      player.preservesPitch = true;
      player.play().catch(() => done(false));
    });
  }

  async function speakAudio(text) {
    const gen = generation;
    const parts = audioParts(text);
    let next = clip(parts[0]);
    for (let i = 0; i < parts.length; i++) {
      const blob = await next;
      if (gen !== generation) return false;
      if (i + 1 < parts.length) { next = clip(parts[i + 1]); next.catch(() => {}); }
      if (!(await playClip(blob))) return false;
    }
    return true;
  }

  /* Speak text; resolves true when finished, false if interrupted. Audio voices throw
   * if their audio can't be made (no key, daily limit, no internet). */
  function speak(text) {
    return engine() === "system" ? speakSystem(text) : speakAudio(text);
  }

  function cancel() {
    generation++;
    synth?.cancel();
    stopPlaying?.();
  }

  return {
    supported: "speechSynthesis" in window || "Audio" in window,
    initSRE, nodeToText, saySigns, speak, cancel, voices, prefs, mathmlToSpeech,
    engine, clip, prefetch, playClip, unlock, chunk,
    KOKORO, GEMINI,
    set onStatus(fn) { onStatus = fn; },
    get generation() { return generation; },
    setStyle(style) { initSRE(style); },
  };
})();
