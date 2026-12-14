---
name: web-research
description: Conducts multi-source web research, structured comparisons, and changelog/release monitoring with verified URLs and Discord-friendly citations. Use when a task requires investigating multiple web pages, comparing options/prices/specs, or checking live websites for updates. Don't use for purely local file or spreadsheet tasks.
---

# Web Research

## Approach

1. **Gather primary sources first:** Prefer official docs, release notes, changelogs, and primary data pages over aggregator summaries.
2. **Fetch cleanly:** Use `read_url` / web search tools or Python `httpx` + `beautifulsoup4` when parsing structured pages, RSS/Atom feeds, or JSON endpoints. Verify dates and version numbers explicitly against the page content.
3. **Cross-check key facts:** For prices, release dates, specs, or status claims, verify across at least two sources when possible and note the exact date observed.
4. **Format for Discord:**
   - Lead with the bottom-line answer in 1–3 sentences, followed by tight bullets or a compact comparison.
   - Cite sources as Discord masked links with angle brackets to suppress noisy embed spam: `[Source Name](<https://example.com/...>)`.
   - If the output is a large multi-table comparison or deep report, write a clean interactive page to `<job_dir>/out/page/index.html` (following the `interactive-pages` skill) and return a short executive summary.
   - Never fabricate URLs, numbers, or quotes — if a site blocks automated access, state that clearly.
