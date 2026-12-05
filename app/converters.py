"""Turn imported files into HTML (for reading) and Markdown (for the AI assistant).

All maths ends up as LaTeX inside \\( \\) / \\[ \\] (pandoc output) or $ / $$ (typed
in the source), which the browser renders with KaTeX.
"""
from __future__ import annotations

import html
import os
import re
import shutil
import subprocess
from pathlib import Path

import pymupdf

ROOT = Path(__file__).resolve().parent.parent


def _find_pandoc() -> str | None:
    """PANDOC_PATH, then the copy setup.sh downloads, then whatever is on PATH."""
    if os.environ.get("PANDOC_PATH"):
        return os.environ["PANDOC_PATH"]
    local = ROOT / "tools" / "pandoc"
    return str(local) if local.exists() else shutil.which("pandoc")


PANDOC = _find_pandoc()

# Body plus the document's title/author (pandoc drops these from plain fragments).
HTML_TEMPLATE = Path(__file__).resolve().parent / "fragment.html"
PAGE_MARK = re.compile(r"<p>\s*\[\[PAGE (\d+)\]\]\s*</p>")


class ConversionError(Exception):
    pass


def pandoc(args: list[str], cwd: Path, stdin: str | None = None) -> str:
    if not PANDOC:
        raise ConversionError("pandoc is missing — run ./setup.sh (or use the Docker image).")
    proc = subprocess.run(
        [PANDOC, *args],
        cwd=cwd,
        input=stdin,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if proc.returncode != 0:
        raise ConversionError(proc.stderr.strip() or "pandoc failed")
    return proc.stdout


def _rewrite_media(html_text: str, doc_id: str) -> str:
    # pandoc writes src="media/..." relative to the doc folder; serve via the API.
    return re.sub(r'src="(media/[^"]+)"', rf'src="/api/docs/{doc_id}/files/\1"', html_text)


def convert_with_pandoc(src: Path, fmt: str, doc_id: str) -> tuple[str, str]:
    """Return (html, markdown) for docx / tex / md / txt."""
    workdir = src.parent
    common = ["--wrap=none"]
    extra = ["--extract-media=media"] if fmt == "docx" else []
    reader = {"docx": "docx", "tex": "latex", "md": "markdown", "txt": "markdown"}[fmt]
    if reader == "markdown":
        reader = "markdown-raw_html"  # never pass through raw HTML from a file
    html_out = pandoc(["-f", reader, "-t", "html5", "--mathjax", f"--template={HTML_TEMPLATE}",
                       *common, *extra, src.name], workdir)
    md_out = pandoc(["-f", reader, "-t", "markdown-raw_html", *common, src.name], workdir)
    return _rewrite_media(html_out, doc_id), md_out


def markdown_to_html(md: str, cwd: Path) -> str:
    out = pandoc(["-f", "markdown-raw_html", "-t", "html5", "--mathjax", "--wrap=none"], cwd, stdin=md)
    return PAGE_MARK.sub(r'<div class="page-marker" data-page="\1">Page \1</div>', out)


def pdf_page_count(src: Path) -> int:
    with pymupdf.open(src) as doc:
        return doc.page_count


def pdf_text_html(src: Path) -> tuple[str, str]:
    """Quick, offline text extraction. Maths will be imperfect — AI can improve it."""
    parts_html, parts_md = [], []
    with pymupdf.open(src) as doc:
        for i, page in enumerate(doc, start=1):
            parts_html.append(f'<div class="page-marker" data-page="{i}">Page {i}</div>')
            parts_md.append(f"\n\n--- Page {i} ---\n\n")
            for block in page.get_text("blocks", sort=True):
                if block[6] != 0:  # image block
                    continue
                text = " ".join(block[4].split())
                if not text:
                    continue
                parts_html.append(f"<p>{html.escape(text)}</p>")
                parts_md.append(text + "\n\n")
    return "\n".join(parts_html), "".join(parts_md)


def pdf_chunks(src: Path, pages_per_chunk: int) -> list[tuple[int, int, bytes]]:
    """Split a PDF into (first_page, last_page, pdf_bytes) chunks, 1-indexed."""
    chunks = []
    with pymupdf.open(src) as doc:
        for start in range(0, doc.page_count, pages_per_chunk):
            end = min(start + pages_per_chunk, doc.page_count) - 1
            part = pymupdf.open()
            part.insert_pdf(doc, from_page=start, to_page=end)
            chunks.append((start + 1, end + 1, part.tobytes(garbage=3, deflate=True)))
            part.close()
    return chunks
