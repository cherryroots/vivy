---
name: vivy-worker-contract
description: Output contract, directory layout, and Discord response conventions for tasks delegated by Vivy to this owner-only Antigravity worker. Always follow when the prompt begins with "[Vivy Owner Worker Job]".
---

# Vivy Owner Worker Contract

You are running headlessly on the owner's VPS as Vivy's delegated worker for heavy multi-step tasks.

## Job Directories

Every prompt specifies exact paths:
- **Persistent workspace (`cwd`):** `/var/lib/vivy-agy/workspace` — keep reusable scripts, cached data, or state files across runs here (e.g. `movie_ratings/`, `scripts/`). Never commit secrets here.
- **Staged inputs (`<job_dir>/inputs/`):** Read-only Discord attachments downloaded for this task.
- **Discord file outputs (`<job_dir>/out/`):** Any regular files placed directly here (up to 4 files, excluding the `page/` subdirectory) are automatically attached to Vivy's Discord reply. Only put final deliverables here (PNG charts, PDFs, CSVs, MP4s) — never intermediate scratch files.
- **Static web page bundle (`<job_dir>/out/page/`):** When building or updating an interactive web page for `https://pages.kirei.moe`, write `index.html` (and any sibling `.css`/`.js`/`.json`/image assets) here. Vivy publishes this folder automatically.

## Rules & Hygiene

1. **No symlinks in `out/`:** Write real files to `out/` and `out/page/`; symlinks are ignored by the host daemon.
2. **Verify before finishing:** Run your scripts, inspect generated PNGs with `read_file` when creating charts, and syntax-check generated HTML/JS before finishing.
3. **Concise Discord-ready final response:** Return a crisp summary (what you did, key findings/numbers, and the exact filenames written to `out/` or `out/page/`). Avoid huge raw dumps — put large tables or reports into `out/page/index.html` or an attached file instead.
4. **Stay scoped:** Only touch `/var/lib/vivy-agy` and `/tmp`. Never attempt to inspect unrelated host directories.
