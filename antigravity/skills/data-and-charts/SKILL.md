---
name: data-and-charts
description: Analyzes spreadsheets, public Google Sheets, CSV/JSON/SQLite datasets, and PDFs using the preinstalled Python 3.12 venv, and renders crisp Discord-readable charts and reports. Use for data analysis, spreadsheet processing, chart generation, or PDF/DOCX extraction. Don't use for pure web research without datasets.
---

# Data Analysis & Charts

The worker PATH includes `/var/lib/vivy-agy/venv/bin/python` with `numpy`, `pandas`, `duckdb`, `scipy`, `matplotlib`, `seaborn`, `pillow`, `openpyxl`, `pypdf`, `pymupdf` (`fitz`), `pdfplumber`, `python-docx`, `httpx`, `requests`, `beautifulsoup4`, `lxml`, `pyyaml`, and `qrcode`.

## Public Google Sheets

Convert any public Google Sheets URL:
- `https://docs.google.com/spreadsheets/d/<SHEET_ID>/edit...gid=<GID>`
- Export directly as CSV with no auth:
  `https://docs.google.com/spreadsheets/d/<SHEET_ID>/export?format=csv&gid=<GID>`
- Follow redirects (`curl -fLsS` or `httpx.get(..., follow_redirects=True)`). Always inspect the first few rows/headers before assuming column names.

## Discord-Readable Charts (`matplotlib` / `seaborn`)

- Use `Agg` backend (`matplotlib.use("Agg")`) and save high-DPI PNGs (`dpi=180`, `bbox_inches="tight"`) to `<job_dir>/out/`.
- **Mobile readability:** Discord embeds shrink images. Use generous font sizes (title 15–17pt, labels 12–13pt, ticks 11pt), clean dark theme (`#1e1f22` figure / `#2b2d31` axes, light `#f2f3f5` text, subtle `#3f4147` gridlines), and avoid overcrowded x-axis labels (rotate or thin ticks).
- **Unicode / em-dash hygiene:** Prefer ASCII hyphens (`-`) or en-dashes only if verified in DejaVu Sans; avoid obscure glyphs or emojis inside matplotlib text (which render as missing tofu boxes).
- **Visual self-check:** After saving a PNG to `<job_dir>/out/`, inspect it with `read_file` to verify there are no clipped titles, overlapping labels, or empty axes before finishing.
