/* Offline natural voices (Kokoro), made in the background so the page stays smooth.
 *
 * The first use downloads the voice model (about 90 MB) and the code that runs it.
 * The browser keeps both, so after that it works without internet.
 */
const LIBRARY = "https://cdn.jsdelivr.net/npm/kokoro-js@1.2.1/dist/kokoro.web.js";
const MODEL = "onnx-community/Kokoro-82M-v1.0-ONNX";

let loading = null;

function load() {
  loading ??= (async () => {
    const { KokoroTTS } = await import(LIBRARY);
    const tts = await KokoroTTS.from_pretrained(MODEL, {
      dtype: "q8",
      device: "wasm",
      progress_callback: (p) => {
        if (p.status === "progress" && p.total > 5e6) postMessage({ type: "progress", loaded: p.loaded, total: p.total });
      },
    });
    postMessage({ type: "ready" });
    return tts;
  })().catch((e) => {
    loading = null;
    throw e;
  });
  return loading;
}

/* One passage at a time, in the order asked. */
let queue = Promise.resolve();
self.onmessage = ({ data }) => {
  const { id, text, voice } = data;
  queue = queue.then(async () => {
    try {
      const tts = await load();
      const audio = await tts.generate(text, { voice });
      const pcm = audio.audio;
      self.postMessage({ type: "done", id, pcm, rate: audio.sampling_rate }, [pcm.buffer]);
    } catch (e) {
      self.postMessage({ type: "error", id, message: String(e?.message || e) });
    }
  });
};
