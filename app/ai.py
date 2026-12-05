"""Claude API features: PDF maths transcription and the study assistant."""
from __future__ import annotations

import base64
import os
from collections.abc import Iterator

import anthropic

MODEL = "claude-opus-5-5"
# On a safety-classifier refusal, the API retries the same request on a fallback model.
FALLBACK = {"betas": ["server-side-fallback-2026-07-01"], "fallbacks": "default"}

_client: anthropic.Anthropic | None = None


def available() -> bool:
    return bool(os.environ.get("ANTHROPIC_API_KEY") or os.environ.get("ANTHROPIC_AUTH_TOKEN"))


def client() -> anthropic.Anthropic:
    global _client
    if _client is None:
        _client = anthropic.Anthropic()
    return _client


def reset_client() -> None:
    global _client
    _client = None


def check_key(key: str) -> None:
    """Raise anthropic.AuthenticationError if the key is bad."""
    anthropic.Anthropic(api_key=key).models.retrieve(MODEL)


def _text_of(message) -> str:
    return "".join(b.text for b in message.content if b.type == "text")


# ---------------------------------------------------------------- transcription

TRANSCRIBE_SYSTEM = """You transcribe PDF pages from educational material into Markdown so they can be displayed and read aloud.

Rules:
- Reproduce the text faithfully and completely, in reading order. Do not summarise, correct or add commentary.
- Write every mathematical expression in LaTeX: inline maths as $...$ and display maths as $$...$$ on their own lines. Use standard LaTeX that KaTeX supports (align environments go inside $$...$$ as \\begin{aligned}...\\end{aligned}).
- Use Markdown headings, lists and tables to mirror the document's structure.
- For figures or diagrams, write a short description in italics, e.g. *[Figure: graph of y = x^2 with its vertex at the origin]*.
- Drop running headers, footers and page numbers.
- At the start of each page write a line containing only [[PAGE n]], where n is the page number you are told.
- Output only the transcription."""


def transcribe_pdf_chunk(pdf_bytes: bytes, first_page: int, last_page: int) -> str:
    data = base64.standard_b64encode(pdf_bytes).decode()
    with client().beta.messages.stream(
        model=MODEL,
        max_tokens=64000,
        system=TRANSCRIBE_SYSTEM,
        output_config={"effort": "low"},
        messages=[{
            "role": "user",
            "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": data}},
                {"type": "text", "text": f"These are pages {first_page} to {last_page} of the document. Transcribe them."},
            ],
        }],
        **FALLBACK,
    ) as stream:
        message = stream.get_final_message()
    if message.stop_reason == "refusal":
        raise RuntimeError("The model declined to transcribe these pages.")
    text = _text_of(message)
    if message.stop_reason == "max_tokens":
        text += "\n\n*[Transcription cut off — these pages were too long.]*"
    return text


# ---------------------------------------------------------------- study assistant

TUTOR_SYSTEM = """You are a patient, encouraging study assistant inside a document reader used by students and teachers.

The student has opened one or more documents, given to you inside <document> tags (or as attached PDFs). Ground your answers in them and say which document or section you are drawing on. If something isn't covered by the documents, say so, then help from general knowledge.

How to answer:
- Write all maths in LaTeX: $...$ inline and $$...$$ for display. Never use \\( \\) or \\[ \\].
- Explain step by step, defining symbols the first time you use them. Prefer clear, plain language.
- Keep answers focused; use short paragraphs, lists and headings when they help.
- When asked to quiz the student, ask one question at a time and wait for their answer before giving feedback.
- Flashcards: a Markdown table with columns "Front" and "Back".
- Your replies may be read aloud with text-to-speech, so avoid decorative symbols and ASCII art."""


def _doc_blocks(docs: list[dict]) -> list[dict]:
    blocks: list[dict] = []
    for d in docs:
        if d.get("pdf_bytes") is not None:
            blocks.append({
                "type": "document",
                "title": d["name"],
                "source": {
                    "type": "base64",
                    "media_type": "application/pdf",
                    "data": base64.standard_b64encode(d["pdf_bytes"]).decode(),
                },
            })
        else:
            blocks.append({
                "type": "text",
                "text": f'<document name="{d["name"]}">\n{d["markdown"]}\n</document>',
            })
    if blocks:
        blocks[-1]["cache_control"] = {"type": "ephemeral"}  # documents are re-sent every turn
    return blocks


def chat_stream(docs: list[dict], history: list[dict]) -> Iterator[dict]:
    """Yield {"type": "text", "text": ...} events, then {"type": "done"}."""
    messages: list[dict] = []
    for i, turn in enumerate(history):
        if i == 0 and turn["role"] == "user":
            content = _doc_blocks(docs) + [{"type": "text", "text": turn["content"]}]
            messages.append({"role": "user", "content": content})
        else:
            messages.append({"role": turn["role"], "content": turn["content"]})

    with client().beta.messages.stream(
        model=MODEL,
        max_tokens=64000,
        system=TUTOR_SYSTEM,
        output_config={"effort": "medium"},
        cache_control={"type": "ephemeral"},
        messages=messages,
        **FALLBACK,
    ) as stream:
        for text in stream.text_stream:
            yield {"type": "text", "text": text}
        final = stream.get_final_message()
    if final.stop_reason == "refusal":
        yield {"type": "error", "message": "The assistant declined to answer that request."}
    yield {"type": "done"}
