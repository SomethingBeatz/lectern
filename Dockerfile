FROM python:3.13-slim

ARG PANDOC_VERSION=3.14
ARG TARGETARCH

# pandoc converts Word and LaTeX documents (equations included) for the reader.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && ARCH="${TARGETARCH:-$(dpkg --print-architecture)}" \
 && curl -fsSL -o /tmp/pandoc.deb \
      "https://github.com/jgm/pandoc/releases/download/${PANDOC_VERSION}/pandoc-${PANDOC_VERSION}-1-${ARCH}.deb" \
 && apt-get install -y /tmp/pandoc.deb \
 && rm /tmp/pandoc.deb \
 && apt-get purge -y curl && apt-get autoremove -y && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt

COPY app ./app
COPY static ./static

RUN useradd --create-home --uid 1000 lectern && mkdir -p /data && chown lectern /data
USER lectern

ENV DATA_DIR=/data PYTHONUNBUFFERED=1
VOLUME /data
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s CMD python -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8000/healthz')"
CMD ["uvicorn", "app.server:app", "--host", "0.0.0.0", "--port", "8000", "--proxy-headers", "--forwarded-allow-ips", "*"]
