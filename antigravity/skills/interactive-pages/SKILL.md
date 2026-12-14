---
name: interactive-pages
description: Builds self-contained interactive HTML/CSS/JS dashboards, visualizations, and reports for Vivy's Caddy static page host (pages.kirei.moe) under its strict opaque-origin CSP and locally vendored /vendor/ libraries. Use when creating or updating a web page, dashboard, or interactive report for Vivy. Don't use for plain PNG charts or raw text replies.
---

# Interactive Pages (`pages.kirei.moe`)

Static pages written to `<job_dir>/out/page/index.html` are served by Caddy on `https://pages.kirei.moe/p/<id>/` with an opaque-origin CSP.

## Hard CSP Constraints (Must Follow)

- **No external network calls at runtime:** `connect-src 'none'` and `sandbox allow-scripts` are enforced. External CDNs (`cdnjs`, `unpkg`, `jsdelivr`, Google Fonts), `fetch()` to external APIs, and `localStorage` will fail.
- **Inline all data:** Fetch external data (Google Sheets CSV, APIs, etc.) *during this worker run* with Python, then embed the cleaned JSON directly in `<script>` or a sibling `.json` loaded via inline `<script>` data variable (prefer inlining JSON directly in `index.html` so it works under `sandbox allow-scripts` opaque origin without CORS issues on relative `fetch()`).
- **Use ONLY locally vendored `/vendor/` libraries** (never external `<script src="https://...">`):
  - `/vendor/chart.umd.min.js` (Chart.js 4)
  - `/vendor/d3.min.js` (D3.js 7)
  - `/vendor/three.min.js` (Three.js r149 UMD)
  - `/vendor/mermaid.min.js` (Mermaid)
  - `/vendor/Sortable.min.js` (SortableJS)
  - `/vendor/tabulator.min.js` + `/vendor/tabulator_midnight.min.css` (interactive sortable/filterable tables)
  - `/vendor/highlight.min.js` + `/vendor/highlight-dark.min.css` (syntax highlighting)
  - `/vendor/matter.min.js` (2D physics)
  - `/vendor/panzoom.min.js` (pan/zoom containers)
  - `/vendor/confetti.browser.min.js` (confetti)
  - `/vendor/marked.min.js` (Markdown)
  - `/vendor/katex.min.js` + `/vendor/katex.min.css` (math, with `/vendor/fonts/`)
  - `/vendor/pico.min.css` (clean minimal CSS base)

## Design & Verification Checklist

1. **Dark-mode polished & mobile-friendly UI:** Discord users open links from dark mode on both desktop and phone:
   - Always include `<meta name="viewport" content="width=device-width, initial-scale=1">` in `<head>`.
   - Use a cohesive dark palette (`#0f1117` / `#181b24` cards, subtle borders, crisp contrast, responsive grid/flex layout).
   - Keep interactive controls touch-friendly (`min-height: 40px` on buttons, inputs, selects, and tabs).
   - Wrap wide tables, charts, and data grids in horizontal-scroll containers (`overflow-x: auto`) so phones never break horizontal layout.
2. **Real interactivity:** Add search/filter controls, sortable tables, hover tooltips, or tab switches where useful — not just a static wall of numbers.
3. **Self-check before finishing:**
   - Confirm `<job_dir>/out/page/index.html` exists and is non-empty.
   - Verify no external `http://` or `https://` `<script>`/`<link>` tags or runtime `fetch()` calls exist.
   - Extract inline JS and syntax-check it with `node --check` so there are zero runtime syntax errors.
   - For complex layouts/charts, optionally verify visually in headless Chromium (`chrome-devtools` MCP or Playwright) to catch broken layout or console errors before finishing.
   - Keep total page bundle under 10 MiB.
