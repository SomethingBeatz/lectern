# Lectern

A study reader for **PDFs, Word documents and LaTeX** that renders maths properly, **reads documents aloud (equations included)**, and has an **AI study assistant**. Use Claude, OpenAI, Google Gemini, OpenRouter (which has free models) or any OpenAI-compatible service.

- **Import many files at once.** Drag and drop PDFs, `.docx`, `.tex`, Markdown or text files into a library.
- **Real maths everywhere.** Word equation-editor maths, typed LaTeX (`$x^2$`, `$$…$$`, `\(…\)`), and `.tex` files all render with KaTeX. Maths in PDFs saved from Word is rebuilt as LaTeX offline. AI can transcribe any PDF, including scans.
- **Read aloud.** Click any paragraph to start reading from there. Equations are spoken naturally ("x equals the fraction with numerator negative b plus or minus the square root of…") using Speech Rule Engine, with a *Precise* mode for exact structure. You can change the speed and voice, and highlight any text to hear just that part.
- **Voices.** Choose from three kinds:
  - **Natural voices (offline, free):** British and American voices (Kokoro) that run on your computer. The first use downloads the voice once (about 90 MB). After that they work without internet.
  - **Gemini voices:** 30 voices made by Google Gemini, available once a Gemini key is set up in Settings. Google's free tier allows only a few speech requests a day, so Lectern sends long passages at a time and saves the audio, which makes replays free.
  - **This computer's own voices.**
- **Read along with the original PDF.** PDFs open on their original pages, pictures and layout included. The sentence being read is highlighted on the page, and you can click any sentence to start from there. Speech uses the rebuilt text, so equations are read properly. Repeated headers and footers are skipped.
- **Study assistant.** Ask questions about one document or tick several to use them together. Quick actions: summarise, explain the equations, quiz me, flashcards, mock paper, explain simply. Select a passage and press **Explain**. Answers render with LaTeX and can be read aloud too. Conversations are saved: **History** lists previous ones to reopen and continue, newest first. **Download** any answer, or **Export** the whole conversation, as a Word document (equations included) or Markdown; flashcards also download as a CSV for Anki or Quizlet, and mock papers can be saved without their mark scheme.
- **Easy on the eyes.** Light and dark themes, adjustable text size, and a choice of serif, sans or Atkinson Hyperlegible fonts.

Reading and read-aloud work without an API key. The assistant and PDF maths conversion need an API key from one of the supported services. Google Gemini has a free tier, and OpenRouter has free models. In Settings, models are grouped into Free, Paid and Price not listed, and you can show only the free ones. Claude gives the best results on maths-heavy PDFs.

Lectern comes in two forms that share the same interface and Rust backend:

- **Desktop app** for macOS, Windows and Linux. Everything runs on your computer.
- **Self-hosted web app** (Docker). Use it from any browser, including on iPad and iPhone.

---

## Desktop app

Download the installer for your computer from the repository's **Releases** page:

| Computer | File |
|---|---|
| Mac with Apple Silicon (M1 and later) | `Lectern_<version>_aarch64.dmg` |
| Mac with Intel | `Lectern_<version>_x64.dmg` |
| Windows | `Lectern_<version>_x64-setup.exe` (or `.msi`) |
| Linux | `.AppImage`, `.deb` or `.rpm` |

The apps aren't code-signed yet, so the first launch shows a warning:

- **Mac:** right-click Lectern in Applications → **Open** → **Open**. If macOS says the app is damaged, run `xattr -cr /Applications/Lectern.app` in Terminal.
- **Windows:** on the SmartScreen screen click **More info** → **Run anyway**.

Your library is kept in the app's data folder (on a Mac, `~/Library/Application Support/com.somethingbeatz.lectern`). Connect an AI service from **Settings** in the app.

**Updates:** the app checks for a new version when it opens (and twice a day while it stays open). If there is one, it asks before installing, then restarts. To check straight away, open Settings (the gear) and press **Check for updates**. Updates are downloaded from this repository's Releases and are signed, and the app refuses any update that isn't signed with the project's key. On Linux, only the AppImage updates itself; the `.deb` and `.rpm` are updated by installing the new package.

**Making a release:**
1. Bump the version in `desktop/tauri.conf.json` and `desktop/Cargo.toml`, e.g. to `0.2.1`.
2. Push a matching tag, e.g. `git tag v0.2.1 && git push origin v0.2.1`.

The *Desktop apps* workflow builds all four installers (about 15–20 minutes), signs the updates, and publishes the release once they're all done. Installed apps then offer the update. Starting the workflow by hand from the Actions tab makes a draft test build instead. Installed apps don't see drafts.

The update-signing key is in the repository secrets `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, and in `~/.tauri/lectern.key` on the computer that made it. Keep a backup of the key: without it, installed apps can't be updated and everyone would need to reinstall.

---

## iPad and iPhone

Use the self-hosted web app: open it in Safari, tap **Share** → **Add to Home Screen**. It gets its own icon and opens full screen like an app, and read-aloud uses the device's built-in voices. Your server needs to be reachable from the device, ideally over HTTPS (see below).

---

## Deploy with Docker (recommended)

Every push to `main` builds a multi-arch image (amd64 + arm64) and publishes it to GitHub Container Registry at `ghcr.io/somethingbeatz/lectern`.

On your server:

```bash
mkdir lectern && cd lectern
curl -O https://raw.githubusercontent.com/SomethingBeatz/lectern/main/docker-compose.yml
docker compose up -d
docker compose logs lectern | grep "setup code"
```

Open `http://<server>:8000` and create the admin account with the **setup code** from the log. Everything is stored in the `lectern-data` Docker volume.

### Accounts

The browser version always asks people to sign in. Each account has its own documents, conversations, AI keys and saved speech; nobody can see anyone else's.

- **First visit:** create the admin account with the setup code printed in the server log when Lectern starts (or with `APP_PASSWORD`, if you set one). Documents saved before accounts existed become the admin's.
- **Adding people:** the admin opens **Account** (the person icon), then **Add a person** with a username and a starting password. They can change it from the same menu. Admins can also set a new password for someone, or remove an account with all its files.
- **Security:** passwords are stored as Argon2 hashes. Sessions last 30 days, in an HttpOnly cookie. After 5 wrong passwords an account is locked for 15 minutes. Changing a password signs out the account's other devices.
- **Behind HTTPS** (recommended when reachable from the internet), make sure the proxy sends `X-Forwarded-Proto: https` (Caddy does by default), so the session cookie is only ever sent over HTTPS.

The desktop app has no accounts. It's private to the computer it runs on.

**Update:** `docker compose pull && docker compose up -d`

**Build from source instead of pulling:** clone the repo, replace the `image:` line in `docker-compose.yml` with `build: .`, then `docker compose up -d --build`.

### Configuration

All settings are environment variables, usually set in `.env`:

| Variable | Purpose |
|---|---|
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY` | API keys for each service, **shared by every account** (the keys themselves are never shown to anyone). Leave them out to have each person add their own key in **Settings**, which saves it in their account only. |
| `LECTERN_CUSTOM_API_KEY`, `LECTERN_CUSTOM_BASE_URL` | Any OpenAI-compatible service, e.g. `https://api.groq.com/openai/v1`. |
| `LECTERN_PROVIDER`, `LECTERN_MODEL` | Which service to use (`anthropic`, `openai`, `gemini`, `openrouter`, `custom`) and which model. Claude has a default model; the others need a model, either here or chosen in Settings. |
| `APP_PASSWORD` | Optional. Also accepted as the setup code for the first (admin) account. (It used to be a shared password; accounts replace that.) |
| `LECTERN_PORT` | Host port (default `8000`). |
| `LECTERN_IMAGE` | Image to run (default `ghcr.io/somethingbeatz/lectern:latest`). |
| `DATA_DIR` | Where documents are stored inside the container (default `/data`). |

### HTTPS

Put Lectern behind a reverse proxy such as Caddy, Traefik or nginx for HTTPS. With Caddy, for example:

```
lectern.example.com {
    reverse_proxy localhost:8000
}
```

Uploads can be large, so raise the proxy's body-size limit if it has one (nginx: `client_max_body_size 200m;`).

---

## Development

Requires [Rust](https://rustup.rs). On Linux the desktop app also needs `libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf`.

```bash
./setup.sh                    # downloads pandoc into tools/ and desktop/binaries/
./run.sh                      # web server at http://127.0.0.1:8000
cargo test --workspace        # tests

cargo install tauri-cli --version "^2" --locked   # once
cd desktop && cargo tauri dev                     # desktop app
cd desktop && cargo tauri build                   # installer for this computer
```

`cargo tauri build` signs the update bundle, so it needs the signing key:
`export TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/lectern.key)" TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$(cat ~/.tauri/lectern.key.password)"`.
Without the key, build only the installer with `cargo tauri build --no-sign -c '{"bundle":{"createUpdaterArtifacts":false}}'`.

Put an API key (e.g. `GEMINI_API_KEY=...`) in a `.env` file, or connect a service from Settings in the app.

---

## How it works

```
crates/lectern-core/     the backend (library), served over HTTP by both apps
  src/lib.rs             routes, background conversion jobs, the sign-in / desktop-token gate
  src/accounts.rs        browser-version accounts: Argon2 passwords, sessions, lock-out
  src/convert.rs         pandoc (docx/tex/md → HTML + Markdown, answers → Word), PDF text extraction and splitting
  src/export.rs          downloads from the study assistant (Word, Markdown, flashcard CSV)
  src/claude.rs          Claude API: PDF → Markdown/LaTeX transcription, study-assistant chat
  src/openai.rs          the same for OpenAI-format services (OpenAI, Gemini, OpenRouter, custom)
  src/settings.rs        which AI service is used, with a saved key and model for each
  src/pdfmath.rs         offline: rebuilds equations from a PDF's text layer as LaTeX, and
                         splits pages into sentences with their positions (read along)
  src/pdfimages.rs       renders PDF pages and cuts out their pictures (hayro)
  src/tts.rs             Gemini voices: text → speech, saved to the data folder so replays are free
  src/storage.rs         the document library on disk
  src/chats.rs           saved study-assistant conversations (one JSON file each)
crates/lectern-server/   self-hosted server binary (used by the Docker image)
desktop/                 Tauri desktop app: starts the backend on 127.0.0.1 with a random
                         token and opens it in a native window; bundles pandoc
static/                  the interface, embedded into both binaries
  index.html, app.css, app.js   the interface
  speech.js                     read-aloud: KaTeX MathML → Speech Rule Engine → computer voices,
                                natural voices (kokoro-worker.js) or Gemini voices (/api/tts)
  kokoro-worker.js              offline natural voices, run in a background worker
  vendor/                       KaTeX, Speech Rule Engine, marked, DOMPurify (served locally)
```

- **One backend, two shells.** The desktop app runs the same backend as the server, privately: it listens only on 127.0.0.1 and accepts requests only from its own window, which is given a random token at startup.
- **Word and LaTeX** are converted by [pandoc](https://pandoc.org), which the desktop app bundles and the Docker image installs. Word equations become LaTeX, which KaTeX renders.
- **PDFs** are imported straight away. If the PDF's text contains maths (as PDFs saved from Word do), Lectern rebuilds the equations as LaTeX offline, with no AI. It reads each symbol's position and size: thin bars become fractions or square roots, and smaller raised or lowered symbols become powers and subscripts (`src/pdfmath.rs`). That covers most school and college maths. Scanned PDFs, and layouts like matrices, still need AI. With an AI service connected, they are then transcribed into Markdown with LaTeX maths. Claude reads the PDF directly in 8-page chunks. Other services get each page as an image, so choose a model that reads images; free tiers are rate-limited, so Lectern waits and retries. The reader switches to the transcribed version when it's ready. **Original PDF** shows the file itself for comparison.
- **The assistant** gets the selected documents with each question. Converted documents are sent as text; PDFs not yet transcribed are sent as the PDF itself to Claude, or as their extracted text to other services. With Claude, prompt caching keeps follow-up questions cheap.
- **Read-aloud** uses the system's built-in voices. On macOS you can add higher-quality voices under System Settings → Accessibility → Spoken Content. On Linux the desktop app depends on WebKitGTK's speech support, which varies by distribution; if it's silent, use the web version in Chrome or Firefox.

### Limits

- Old binary `.doc` files aren't supported. Open them in Word and save as `.docx`.
- Scanned (image-only) PDFs have no text until they're converted with AI.
- AI transcription can make mistakes. Check important equations against the original PDF.
