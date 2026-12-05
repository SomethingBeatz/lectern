"""Lectern — a study reader for PDFs, Word documents and LaTeX.

Run with ./run.sh, then open http://127.0.0.1:8000
"""
from __future__ import annotations

import json
import os
import re
import shutil
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import base64
import secrets

import anthropic
from dotenv import load_dotenv, set_key
from fastapi import FastAPI, HTTPException, Request, UploadFile
from fastapi.responses import FileResponse, Response, StreamingResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel

from . import ai, converters

ROOT = Path(__file__).resolve().parent.parent
load_dotenv(ROOT / ".env")
DATA = Path(os.environ.get("DATA_DIR", ROOT / "data")).resolve()
SETTINGS_FILE = DATA / "settings.env"  # API key saved from the Settings dialog
LIBRARY = DATA / "library"
STATIC = ROOT / "static"
LIBRARY.mkdir(parents=True, exist_ok=True)
load_dotenv(SETTINGS_FILE, override=True)
APP_PASSWORD = os.environ.get("APP_PASSWORD", "")

KINDS = {".pdf": "pdf", ".docx": "docx", ".tex": "tex", ".md": "md", ".markdown": "md", ".txt": "txt"}
PAGES_PER_CHUNK = 8
ID_RE = re.compile(r"^[0-9a-f]{32}$")

app = FastAPI(title="Lectern")


@app.middleware("http")
async def password_gate(request: Request, call_next):
    """If APP_PASSWORD is set, require it (any username) via HTTP Basic auth."""
    if APP_PASSWORD and request.url.path != "/healthz":
        ok = False
        header = request.headers.get("authorization", "")
        if header.lower().startswith("basic "):
            try:
                _, _, given = base64.b64decode(header[6:]).decode().partition(":")
                ok = secrets.compare_digest(given.encode(), APP_PASSWORD.encode())
            except ValueError:
                ok = False
        if not ok:
            return Response("Password required", status_code=401,
                            headers={"WWW-Authenticate": 'Basic realm="Lectern"'})
    return await call_next(request)


@app.get("/healthz")
def healthz():
    return {"ok": True}
_lock = threading.Lock()
_count_lock = threading.Lock()
_workers = ThreadPoolExecutor(max_workers=4)


# ---------------------------------------------------------------- storage helpers

def doc_dir(doc_id: str) -> Path:
    if not ID_RE.match(doc_id):
        raise HTTPException(404, "No such document")
    d = LIBRARY / doc_id
    if not d.exists():
        raise HTTPException(404, "No such document")
    return d


def read_meta(d: Path) -> dict:
    return json.loads((d / "meta.json").read_text())


def write_meta(d: Path, **changes) -> dict:
    with _lock:
        meta = read_meta(d) if (d / "meta.json").exists() else {}
        meta.update(changes)
        tmp = d / "meta.json.tmp"
        tmp.write_text(json.dumps(meta, indent=2))
        tmp.replace(d / "meta.json")
        return meta


def original_path(d: Path) -> Path:
    return d / read_meta(d)["file"]


# ---------------------------------------------------------------- conversion jobs

def convert(doc_id: str) -> None:
    d = LIBRARY / doc_id
    meta = read_meta(d)
    src = d / meta["file"]
    try:
        if meta["kind"] == "pdf":
            html, md = converters.pdf_text_html(src)
            (d / "content.html").write_text(html)
            (d / "content.md").write_text(md)
            write_meta(d, status="ready", source="pdf-text", pages=converters.pdf_page_count(src))
            if ai.available():
                enhance(doc_id)
        else:
            html, md = converters.convert_with_pandoc(src, meta["kind"], doc_id)
            (d / "content.html").write_text(html)
            (d / "content.md").write_text(md)
            write_meta(d, status="ready", source="pandoc")
    except Exception as e:  # report any failure to the UI
        write_meta(d, status="error", error=str(e))


def enhance(doc_id: str) -> None:
    """Re-read a PDF with Claude so its maths becomes real LaTeX."""
    d = LIBRARY / doc_id
    src = original_path(d)
    chunks = converters.pdf_chunks(src, PAGES_PER_CHUNK)
    write_meta(d, enhancing=True, progress={"done": 0, "total": len(chunks)}, enhance_error=None)
    results: list[str | None] = [None] * len(chunks)
    failures = []
    done = [0]

    def run(i: int) -> None:
        first, last, data = chunks[i]
        try:
            results[i] = ai.transcribe_pdf_chunk(data, first, last)
        except Exception as e:
            failures.append(f"pages {first}–{last}: {e}")
            results[i] = f"[[PAGE {first}]]\n\n*[Pages {first}–{last} could not be transcribed.]*"
        with _count_lock:
            done[0] += 1
            write_meta(d, progress={"done": done[0], "total": len(chunks)})

    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(run, range(len(chunks))))

    if len(failures) == len(chunks):
        write_meta(d, enhancing=False, enhance_error=failures[0])
        return
    md = "\n\n".join(r or "" for r in results)
    html = converters.markdown_to_html(md, d)
    (d / "content.md").write_text(md)
    (d / "content.html").write_text(html)
    write_meta(d, enhancing=False, source="ai",
               enhance_error=("; ".join(failures) if failures else None))


def resume_interrupted() -> None:
    """Finish work that was cut off when the server last stopped."""
    for d in LIBRARY.iterdir():
        if not (d / "meta.json").exists():
            continue
        meta = read_meta(d)
        if meta.get("status") == "converting":
            _workers.submit(convert, meta["id"])
        elif meta.get("enhancing"):
            write_meta(d, enhancing=False)


resume_interrupted()


# ---------------------------------------------------------------- API

@app.get("/api/status")
def status():
    return {"ai": ai.available(), "model": ai.MODEL}


class Settings(BaseModel):
    api_key: str


@app.post("/api/settings")
def save_settings(s: Settings):
    key = s.api_key.strip()
    try:
        ai.check_key(key)
    except anthropic.AuthenticationError:
        raise HTTPException(400, "That API key was not accepted.")
    except anthropic.APIConnectionError:
        raise HTTPException(400, "Couldn't reach the Claude API. Check your internet connection.")
    except anthropic.APIStatusError as e:
        raise HTTPException(400, f"Claude API error: {e.message}")
    SETTINGS_FILE.touch(mode=0o600, exist_ok=True)
    set_key(str(SETTINGS_FILE), "ANTHROPIC_API_KEY", key)
    os.environ["ANTHROPIC_API_KEY"] = key
    ai.reset_client()
    return {"ai": True}


@app.get("/api/docs")
def list_docs():
    docs = []
    for d in LIBRARY.iterdir():
        if (d / "meta.json").exists():
            docs.append(read_meta(d))
    return sorted(docs, key=lambda m: m["created"], reverse=True)


@app.post("/api/docs")
async def upload(files: list[UploadFile]):
    # Check every file before importing any, so one bad file doesn't half-import a batch.
    for f in files:
        name = Path(f.filename or "document").name
        ext = Path(name).suffix.lower()
        if ext == ".doc":
            raise HTTPException(400, f"{name}: the old .doc format isn't supported — open it in Word and save as .docx.")
        if ext not in KINDS:
            raise HTTPException(400, f"{name}: unsupported file type. Use PDF, Word (.docx), LaTeX (.tex), Markdown or text.")
    created = []
    for f in files:
        name = Path(f.filename or "document").name
        ext = Path(name).suffix.lower()
        doc_id = uuid.uuid4().hex
        d = LIBRARY / doc_id
        d.mkdir()
        (d / f"original{ext}").write_bytes(await f.read())
        meta = write_meta(d, id=doc_id, name=Path(name).stem, filename=name, file=f"original{ext}",
                          kind=KINDS[ext], status="converting", created=time.time())
        _workers.submit(convert, doc_id)
        created.append(meta)
    return created


@app.get("/api/docs/{doc_id}")
def get_doc(doc_id: str):
    d = doc_dir(doc_id)
    meta = read_meta(d)
    html_file = d / "content.html"
    meta["html"] = html_file.read_text() if html_file.exists() else ""
    return meta


@app.get("/api/docs/{doc_id}/original")
def get_original(doc_id: str):
    d = doc_dir(doc_id)
    meta = read_meta(d)
    return FileResponse(d / meta["file"], filename=meta["filename"],
                        content_disposition_type="inline")


@app.get("/api/docs/{doc_id}/files/{path:path}")
def get_media(doc_id: str, path: str):
    d = doc_dir(doc_id)
    target = (d / path).resolve()
    if not target.is_relative_to((d / "media").resolve()) or not target.is_file():
        raise HTTPException(404)
    return FileResponse(target)


@app.post("/api/docs/{doc_id}/enhance")
def start_enhance(doc_id: str):
    d = doc_dir(doc_id)
    meta = read_meta(d)
    if meta["kind"] != "pdf":
        raise HTTPException(400, "Only PDFs need AI maths transcription.")
    if not ai.available():
        raise HTTPException(400, "Add a Claude API key in Settings first.")
    if meta.get("enhancing"):
        return meta
    meta = write_meta(d, enhancing=True, progress={"done": 0, "total": 0})
    _workers.submit(enhance, doc_id)
    return meta


class Rename(BaseModel):
    name: str


@app.patch("/api/docs/{doc_id}")
def rename(doc_id: str, r: Rename):
    return write_meta(doc_dir(doc_id), name=r.name.strip() or "Untitled")


@app.delete("/api/docs/{doc_id}")
def delete_doc(doc_id: str):
    shutil.rmtree(doc_dir(doc_id))
    return {"ok": True}


class Turn(BaseModel):
    role: str
    content: str


class ChatRequest(BaseModel):
    doc_ids: list[str]
    messages: list[Turn]


@app.post("/api/chat")
def chat(req: ChatRequest):
    if not ai.available():
        raise HTTPException(400, "Add a Claude API key in Settings to use the study assistant.")
    docs = []
    for doc_id in req.doc_ids:
        d = doc_dir(doc_id)
        meta = read_meta(d)
        if meta.get("status") != "ready":
            continue
        # PDFs not yet transcribed go to Claude as the original PDF, which it reads natively.
        if meta["kind"] == "pdf" and meta.get("source") != "ai":
            docs.append({"name": meta["name"], "pdf_bytes": (d / meta["file"]).read_bytes()})
        else:
            docs.append({"name": meta["name"], "markdown": (d / "content.md").read_text()})

    def events():
        try:
            for ev in ai.chat_stream(docs, [t.model_dump() for t in req.messages]):
                yield f"data: {json.dumps(ev)}\n\n"
        except anthropic.AuthenticationError:
            yield f"data: {json.dumps({'type': 'error', 'message': 'Your API key was rejected. Update it in Settings.'})}\n\n"
        except anthropic.RateLimitError:
            yield f"data: {json.dumps({'type': 'error', 'message': 'Rate limited by the Claude API. Wait a moment and try again.'})}\n\n"
        except anthropic.APIStatusError as e:
            yield f"data: {json.dumps({'type': 'error', 'message': f'Claude API error: {e.message}'})}\n\n"
        except anthropic.APIConnectionError:
            yield f"data: {json.dumps({'type': 'error', 'message': 'Could not reach the Claude API.'})}\n\n"

    return StreamingResponse(events(), media_type="text/event-stream",
                             headers={"Cache-Control": "no-cache"})


@app.get("/")
def index():
    return FileResponse(STATIC / "index.html")


app.mount("/static", StaticFiles(directory=STATIC), name="static")
