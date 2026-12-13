"""Playwright helper preinstalled in Vivy's gVisor sandbox.

Handles the two gVisor/proxy gotchas automatically:
1. Launches Chromium with `--no-sandbox --disable-dev-shm-usage --disable-gpu`.
2. Parses `HTTPS_PROXY` / `HTTP_PROXY` (`http://user:pass@host:port`) into Playwright's
   explicit `{server, username, password}` proxy dict.
"""

from __future__ import annotations

import os
from contextlib import contextmanager
from urllib.parse import urlparse

from playwright.sync_api import Browser, BrowserContext, Page, sync_playwright


def _proxy_config() -> dict[str, str] | None:
    raw = os.environ.get("HTTPS_PROXY") or os.environ.get("HTTP_PROXY")
    if not raw:
        return None
    parsed = urlparse(raw)
    if not parsed.hostname or not parsed.port:
        return None
    cfg: dict[str, str] = {"server": f"{parsed.scheme or 'http'}://{parsed.hostname}:{parsed.port}"}
    if parsed.username:
        cfg["username"] = parsed.username
    if parsed.password:
        cfg["password"] = parsed.password
    return cfg


@contextmanager
def open_page(
    url: str | None = None,
    *,
    width: int = 1280,
    height: int = 800,
    timeout_ms: int = 25_000,
    wait_until: str = "domcontentloaded",
):
    """Context manager yielding a Playwright `Page` configured for gVisor + SSRF proxy."""
    proxy = _proxy_config()
    with sync_playwright() as pw:
        browser: Browser = pw.chromium.launch(
            headless=True,
            args=[
                "--no-sandbox",
                "--disable-setuid-sandbox",
                "--disable-dev-shm-usage",
                "--disable-gpu",
                "--disable-software-rasterizer",
                "--no-zygote",
            ],
            proxy=proxy,
        )
        try:
            ctx: BrowserContext = browser.new_context(
                viewport={"width": width, "height": height},
                ignore_https_errors=False,
            )
            page: Page = ctx.new_page()
            page.set_default_timeout(timeout_ms)
            if url:
                page.goto(url, wait_until=wait_until, timeout=timeout_ms)
            yield page
        finally:
            browser.close()


def fetch_text(
    url: str,
    *,
    screenshot: str | None = None,
    wait_ms: int = 1500,
    max_chars: int = 20_000,
) -> dict[str, object]:
    """Loads `url`, optionally saves a PNG screenshot, and returns title, final URL, and text."""
    with open_page(url) as page:
        if wait_ms > 0:
            page.wait_for_timeout(wait_ms)
        if screenshot:
            page.screenshot(path=screenshot, full_page=False)
        text = page.evaluate("() => document.body ? document.body.innerText : ''") or ""
        return {
            "url": page.url,
            "title": page.title(),
            "text": text[:max_chars],
            "truncated": len(text) > max_chars,
        }
