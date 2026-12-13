# Hardened sandbox image for Vivy (executed under gVisor `runsc`, non-root 65532:65532,
# read-only rootfs, cap-drop=ALL, no-new-privileges).
FROM python:3.12-slim-bookworm

ENV DEBIAN_FRONTEND=noninteractive \
    PYTHONUTF8=1 \
    PYTHONIOENCODING=utf-8 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=1 \
    PLAYWRIGHT_BROWSERS_PATH=/opt/playwright \
    PATH="/opt/venv/bin:/usr/local/bin:/usr/bin:/bin"

# System CLI, media, document, font, and Node.js packages.
RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    curl \
    ffmpeg \
    fonts-dejavu-core \
    fonts-liberation \
    fonts-noto-color-emoji \
    fonts-noto-core \
    git \
    graphviz \
    imagemagick \
    jq \
    librsvg2-bin \
    nodejs \
    pandoc \
    ripgrep \
    sox \
    sqlite3 \
    unzip \
    zip \
    && rm -rf /var/lib/apt/lists/*

# Isolated Python virtualenv with data, plotting, document, PDF, web, and media libraries.
RUN python3 -m venv /opt/venv \
    && /opt/venv/bin/pip install --upgrade pip \
    && /opt/venv/bin/pip install \
        beautifulsoup4 \
        cairosvg \
        duckdb \
        httpx \
        lxml \
        matplotlib \
        numpy \
        openpyxl \
        pandas \
        pdfplumber \
        pillow \
        playwright \
        pymupdf \
        pypdf \
        python-docx \
        python-pptx \
        pyyaml \
        qrcode \
        requests \
        scipy \
        seaborn \
        sympy \
        tomlkit \
        typst \
        yt-dlp

# Install Playwright Chromium + OS runtime libraries, readable by non-root UID 65532.
RUN apt-get update && apt-get install -y --no-install-recommends libatomic1 \
    && mkdir -p /opt/playwright \
    && /opt/venv/bin/playwright install --with-deps chromium \
    && chmod -R a+rX /opt/playwright \
    && rm -rf /var/lib/apt/lists/* /root/.cache

# Preinstall helper that launches Playwright Chromium cleanly under gVisor + authenticated proxy.
COPY vivy_browse.py /opt/venv/lib/python3.12/site-packages/vivy_browse.py

# Pre-warm matplotlib's font cache into a read-only dir so chart runs skip font scanning.
RUN mkdir -p /opt/matplotlib \
    && MPLCONFIGDIR=/opt/matplotlib /opt/venv/bin/python3 -c "import matplotlib; matplotlib.use('Agg'); import matplotlib.pyplot as plt; plt.figure()" \
    && chmod -R a+rX /opt/matplotlib

# Dedicated unprivileged user and mount points.
RUN /usr/sbin/groupadd --gid 65532 sandbox \
    && /usr/sbin/useradd --uid 65532 --gid 65532 --home-dir /tmp --shell /bin/bash --no-create-home sandbox \
    && mkdir -p /work /workspace \
    && chown 65532:65532 /work /workspace

USER 65532:65532
WORKDIR /work
