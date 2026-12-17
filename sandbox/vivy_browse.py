"""Playwright helper preinstalled in Vivy's gVisor sandbox.

Handles the two gVisor/proxy gotchas automatically:
1. Launches Chromium with `--no-sandbox --disable-dev-shm-usage --disable-gpu`.
2. Parses `HTTPS_PROXY` / `HTTP_PROXY` (`http://user:pass@host:port`) into Playwright's
   explicit `{server, username, password}` proxy dict.
"""

from __future__ import annotations

import os
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import unquote, urlparse

from playwright.sync_api import Browser, BrowserContext, Page, sync_playwright  # type: ignore[import-not-found]

_DEFAULT_PROXY_PORTS = {
    "http": 80,
    "https": 443,
    "socks4": 1080,
    "socks5": 1080,
    "socks5h": 1080,
}


def _proxy_config() -> dict[str, str] | None:
    raw = (
        os.environ.get("HTTPS_PROXY")
        or os.environ.get("https_proxy")
        or os.environ.get("HTTP_PROXY")
        or os.environ.get("http_proxy")
    )
    if not raw or not raw.strip():
        return None
    parsed = urlparse(raw.strip())
    host = parsed.hostname
    if not host:
        return None
    scheme = (parsed.scheme or "http").lower()
    try:
        port = parsed.port or _DEFAULT_PROXY_PORTS.get(scheme)
    except ValueError:
        return None
    if not port:
        return None
    formatted_host = f"[{host}]" if ":" in host else host
    cfg: dict[str, str] = {"server": f"{scheme}://{formatted_host}:{port}"}
    if parsed.username is not None:
        cfg["username"] = unquote(parsed.username)
    if parsed.password is not None:
        cfg["password"] = unquote(parsed.password)
    return cfg


@contextmanager
def open_page(
    url: str | None = None,
    *,
    width: int = 1280,
    height: int = 800,
    timeout_ms: int = 25_000,
    wait_until: str = "domcontentloaded",
) -> Iterator[Page]:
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
                "--disable-extensions",
                "--disable-background-networking",
                "--mute-audio",
            ],
            proxy=proxy,
        )
        try:
            ctx: BrowserContext = browser.new_context(
                viewport={"width": width, "height": height},
                ignore_https_errors=False,
            )
            try:
                page: Page = ctx.new_page()
                page.set_default_timeout(timeout_ms)
                if url:
                    page.goto(url, wait_until=wait_until, timeout=timeout_ms)
                yield page
            finally:
                ctx.close()
        finally:
            browser.close()


def fetch_text(
    url: str,
    *,
    screenshot: str | None = None,
    wait_ms: int = 1500,
    max_chars: int = 20_000,
    timeout_ms: int = 25_000,
    wait_until: str = "domcontentloaded",
    width: int = 1280,
    height: int = 800,
    full_page: bool = False,
) -> dict[str, object]:
    """Loads `url`, optionally saves a PNG screenshot, and returns title, final URL, and text."""
    with open_page(
        url,
        width=width,
        height=height,
        timeout_ms=timeout_ms,
        wait_until=wait_until,
    ) as page:
        if wait_ms > 0:
            page.wait_for_timeout(wait_ms)
        if screenshot:
            shot_path = Path(screenshot)
            shot_path.parent.mkdir(parents=True, exist_ok=True)
            page.screenshot(path=str(shot_path), full_page=full_page)
        text = page.evaluate("() => document.body ? document.body.innerText : ''") or ""
        return {
            "url": page.url,
            "title": page.title(),
            "text": text[:max_chars],
            "truncated": len(text) > max_chars,
        }
