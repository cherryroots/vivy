---
name: web-research
description: Conducts multi-source web research, structured comparisons, and changelog/release monitoring with verified URLs and Discord-friendly citations. Use when a task requires investigating multiple web pages, comparing options/prices/specs, or checking live websites for updates. Don't use for purely local file or spreadsheet tasks.
---

# Web Research

## Approach

1. **Gather primary sources first:** Prefer official docs, release notes, changelogs, and primary data pages over aggregator summaries.
2. **Fetch cleanly (static first, headless browser when needed):**
   - For static pages, RSS/Atom feeds, or JSON endpoints, prefer `read_url` / web search or Python `httpx` + `beautifulsoup4` (fast and lightweight).
   - For JS-rendered apps, interactive tables, showtimes/prices, or visual screenshots, use the configured **`chrome-devtools` MCP server** (isolated headless Chromium: `navigate_page`, `click`, `fill`, `take_snapshot`, `take_screenshot`, `list_network_requests`) or Playwright in Python. Never attempt to bypass CAPTCHAs or anti-bot walls; if a site blocks automated access, report that clearly.
3. **Cross-check key facts:** For prices, release dates, specs, or status claims, verify across at least two sources when possible and note the exact date observed.
4. **Format for Discord:**
   - Lead with the bottom-line answer in 1–3 sentences, followed by tight bullets or a compact comparison.
   - Cite sources as Discord masked links with angle brackets to suppress noisy embed spam: `[Source Name](<https://example.com/...>)`.
   - If the output is a large multi-table comparison or deep report, write a clean interactive page to `<job_dir>/out/page/index.html` (following the `interactive-pages` skill) and return a short executive summary.
   - Never fabricate URLs, numbers, or quotes — if a site blocks automated access, state that clearly.
