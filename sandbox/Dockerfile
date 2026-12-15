# Hardened sandbox image for Vivy (executed under gVisor `runsc`, non-root 65532:65532,
# read-only rootfs, cap-drop=ALL, no-new-privileges).
FROM python:3.12-slim-bookworm

ENV DEBIAN_FRONTEND=noninteractive \
    PYTHONUTF8=1 \
    PYTHONIOENCODING=utf-8 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=1 \
    PLAYWRIGHT_BROWSERS_PATH=/opt/playwright \
    NUMBA_CACHE_DIR=/tmp/numba_cache \
    SOUNDFONT_PATH=/usr/share/sounds/sf2/FluidR3_GM.sf2 \
    PATH="/opt/venv/bin:/usr/local/bin:/usr/bin:/bin"

# System CLI, media, document, font, and Node.js packages.
RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    curl \
    espeak-ng \
    ffmpeg \
    fluid-soundfont-gm \
    fluidsynth \
    fonts-dejavu-core \
    fonts-liberation \
    fonts-noto-color-emoji \
    fonts-noto-core \
    git \
    graphviz \
    imagemagick \
    jq \
    librsvg2-bin \
    libsndfile1 \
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
        imageio \
        imageio-ffmpeg \
        kokoro-onnx \
        librosa \
        lxml \
        matplotlib \
        mido \
        moviepy \
        mutagen \
        noisereduce \
        numpy \
        opencv-python-headless \
        openpyxl \
        opensimplex \
        pandas \
        pdfplumber \
        pedalboard \
        pillow \
        playwright \
        pretty_midi \
        pydub \
        pyfluidsynth \
        pyloudnorm \
        pymupdf \
        pypdf \
        python-docx \
        python-pptx \
        pyyaml \
        qrcode \
        requests \
        scikit-image \
        scipy \
        seaborn \
        soundfile \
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

# Bake Kokoro-82M v1.0 ONNX model and voice pack for 100% offline CPU TTS (~350 MB).
RUN mkdir -p /opt/kokoro \
    && curl -fsSL "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/kokoro-v1.0.onnx" -o /opt/kokoro/kokoro-v1.0.onnx \
    && curl -fsSL "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/voices-v1.0.bin" -o /opt/kokoro/voices-v1.0.bin \
    && chmod -R a+rX /opt/kokoro

# Preinstall helpers for Playwright Chromium and offline Kokoro-82M TTS.
COPY vivy_browse.py /opt/venv/lib/python3.12/site-packages/vivy_browse.py
COPY vivy_tts.py /opt/venv/lib/python3.12/site-packages/vivy_tts.py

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

# Verify offline Kokoro TTS, audio DSP/MIDI, and creative video/image stack as unprivileged UID 65532.
RUN /opt/venv/bin/python3 -c "import os, cv2, imageio, librosa, mido, moviepy, mutagen, noisereduce, opensimplex, pedalboard, pretty_midi, pydub, pyloudnorm, skimage, soundfile, vivy_tts; assert os.path.isfile(os.environ['SOUNDFONT_PATH']); info = vivy_tts.speak('Ready.', '/tmp/smoke.mp3'); assert info['duration_secs'] > 0; os.remove('/tmp/smoke.mp3')"
