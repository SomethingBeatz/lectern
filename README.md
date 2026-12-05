# Lectern

A study reader for **PDFs, Word documents and LaTeX** that renders maths properly, **reads documents aloud (equations included)**, and has an **AI study assistant** powered by Claude.

- **Import many files at once.** Drag and drop PDFs, `.docx`, `.tex`, Markdown or text files into a library.
- **Real maths everywhere.** Word equation-editor maths, typed LaTeX (`$x^2$`, `$$…$$`, `\(…\)`), and `.tex` files all render with KaTeX. Maths in PDFs is turned into LaTeX by Claude, page by page.
- **Read aloud.** Click any paragraph to start reading from there. Equations are spoken naturally ("x equals the fraction with numerator negative b plus or minus the square root of…") using Speech Rule Engine, with a *Precise* mode for exact structure. You can change the speed and voice, and highlight any text to hear just that part.
- **Study assistant.** Ask questions about one document or tick several to use them together. Quick actions: summarise, explain the equations, quiz me, flashcards, explain simply. Select a passage and press **Explain**. Answers render with LaTeX and can be read aloud too.
- **Easy on the eyes.** Light and dark themes, adjustable text size, and a choice of serif, sans or Atkinson Hyperlegible fonts.

Reading and read-aloud work without an API key. The assistant and PDF maths conversion need a [Claude API key](https://console.anthropic.com/settings/keys).

---

## Deploy with Docker (recommended)

Every push to `main` builds a multi-arch image (amd64 + arm64) and publishes it to GitHub Container Registry at `ghcr.io/somethingbeatz/lectern`.

On your server:

```bash
mkdir lectern && cd lectern
# Copy docker-compose.yml from the repo here (the repo is private, so download it from GitHub while signed in).
cat > .env <<'EOF'
LECTERN_IMAGE=ghcr.io/somethingbeatz/lectern:latest
ANTHROPIC_API_KEY=sk-ant-...
APP_PASSWORD=choose-a-password
EOF

# The repository is private, so its image is private too: log in once with a GitHub
# personal access token (classic) that has the read:packages scope.
echo "<token>" | docker login ghcr.io -u <github-username> --password-stdin

docker compose up -d
```

Open `http://<server>:8000`. Your library is stored in the `lectern-data` Docker volume.

**Update:** `docker compose pull && docker compose up -d`

**Build from source instead of pulling:** clone the repo, replace the `image:` line in `docker-compose.yml` with `build: .`, then `docker compose up -d --build`.

### Configuration

All settings are environment variables, usually set in `.env`:

| Variable | Purpose |
|---|---|
| `ANTHROPIC_API_KEY` | Claude API key. Can also be added from **Settings** in the app, which saves it in the data volume. |
| `APP_PASSWORD` | If set, the browser asks for this password (any username). **Set this whenever the app is reachable from the internet.** Anyone who can open the app can use your API key. |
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

## Run locally without Docker

Requires Python 3.11+ on macOS or Linux.

```bash
./setup.sh   # creates .venv, installs packages, downloads pandoc if needed
./run.sh     # http://127.0.0.1:8000
```

Put `ANTHROPIC_API_KEY=...` in a `.env` file, or add the key from Settings in the app.

---

## How it works

```
app/
  server.py      FastAPI: library storage, uploads, conversion jobs, chat streaming, password gate
  converters.py  pandoc (docx/tex/md → HTML + Markdown), PyMuPDF (PDF text, page chunking)
  ai.py          Claude: PDF → Markdown/LaTeX transcription, study-assistant chat
  fragment.html  pandoc template (keeps document titles)
static/
  index.html, app.css, app.js   the interface
  speech.js                     read-aloud: KaTeX MathML → Speech Rule Engine → Web Speech API
  vendor/                       KaTeX, Speech Rule Engine, marked, DOMPurify (served locally)
```

- **Word and LaTeX** are converted by [pandoc](https://pandoc.org). Word equations become LaTeX, which KaTeX renders.
- **PDFs** are imported straight away as plain text. With an API key, Claude (`claude-opus-5-5`) then transcribes them in 8-page chunks into Markdown with LaTeX maths, and the reader switches to that version when it's ready. **Original PDF** shows the file itself for comparison.
- **The assistant** gets the selected documents with each question. Converted documents are sent as text; PDFs not yet transcribed are sent as the PDF itself. Prompt caching keeps follow-up questions cheap.
- **Read-aloud** uses the browser's built-in voices. Chrome and Edge include good online voices; on macOS you can add higher-quality voices under System Settings → Accessibility → Spoken Content.

### Limits

- Old binary `.doc` files aren't supported. Open them in Word and save as `.docx`.
- Scanned (image-only) PDFs have no text until they're converted with AI.
- AI transcription can make mistakes. Check important equations against the original PDF.
