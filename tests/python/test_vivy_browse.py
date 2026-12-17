from __future__ import annotations

import importlib
import sys
import types
from pathlib import Path
from typing import Any, Self

import pytest


def _install_playwright_stub() -> tuple[Any, dict[str, Any]]:
    state: dict[str, Any] = {
        "launch_kwargs": None,
        "context_kwargs": None,
        "goto_calls": [],
        "screenshot_calls": [],
        "ctx_closed": False,
        "browser_closed": False,
    }

    class _FakePage:
        def __init__(self) -> None:
            self.url = "https://example.com/final"
            self.default_timeout: int | None = None

        def set_default_timeout(self, ms: int) -> None:
            self.default_timeout = ms

        def goto(self, url: str, *, wait_until: str, timeout: int) -> None:
            state["goto_calls"].append({"url": url, "wait_until": wait_until, "timeout": timeout})

        def wait_for_timeout(self, ms: int) -> None:
            state["wait_ms"] = ms

        def screenshot(self, *, path: str, full_page: bool) -> None:
            state["screenshot_calls"].append({"path": path, "full_page": full_page})
            Path(path).write_bytes(b"\x89PNG\r\n\x1a\n")

        def evaluate(self, _expr: str) -> str:
            return "Hello browser world!"

        def title(self) -> str:
            return "Example Title"

    class _FakeContext:
        def new_page(self) -> _FakePage:
            return _FakePage()

        def close(self) -> None:
            state["ctx_closed"] = True

    class _FakeBrowser:
        def new_context(self, **kwargs: Any) -> _FakeContext:
            state["context_kwargs"] = kwargs
            return _FakeContext()

        def close(self) -> None:
            state["browser_closed"] = True

    class _FakeChromium:
        def launch(self, **kwargs: Any) -> _FakeBrowser:
            state["launch_kwargs"] = kwargs
            return _FakeBrowser()

    class _FakePw:
        chromium = _FakeChromium()

        def __enter__(self) -> Self:
            return self

        def __exit__(self, *args: object) -> None:
            return None

    pw_pkg = types.ModuleType("playwright")
    pw_sync = types.ModuleType("playwright.sync_api")
    pw_sync.Browser = object  # type: ignore[attr-defined]
    pw_sync.BrowserContext = object  # type: ignore[attr-defined]
    pw_sync.Page = object  # type: ignore[attr-defined]
    pw_sync.sync_playwright = lambda: _FakePw()  # type: ignore[attr-defined]
    sys.modules["playwright"] = pw_pkg
    sys.modules["playwright.sync_api"] = pw_sync

    import vivy_browse

    return importlib.reload(vivy_browse), state


def test_proxy_config_handles_ports_ipv6_unquote_and_lowercase(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    vivy_browse, _ = _install_playwright_stub()

    for var in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        monkeypatch.delenv(var, raising=False)
    assert vivy_browse._proxy_config() is None

    # Lowercase http_proxy with default port 80 and percent-encoded credentials
    monkeypatch.setenv("http_proxy", "http://user%40name:p%40ss%3A1@proxy.internal")
    assert vivy_browse._proxy_config() == {
        "server": "http://proxy.internal:80",
        "username": "user@name",
        "password": "p@ss:1",
    }

    # HTTPS_PROXY overrides HTTP_PROXY, default port 443, IPv6 bracketed host
    monkeypatch.setenv("HTTPS_PROXY", "https://[2001:db8::1]")
    assert vivy_browse._proxy_config() == {
        "server": "https://[2001:db8::1]:443",
    }

    monkeypatch.setenv("HTTPS_PROXY", "socks5://[::1]:1081")
    assert vivy_browse._proxy_config() == {
        "server": "socks5://[::1]:1081",
    }

    # Malformed port returns None cleanly instead of raising ValueError
    monkeypatch.setenv("HTTPS_PROXY", "http://[::1]:notaport")
    assert vivy_browse._proxy_config() is None
    monkeypatch.setenv("HTTPS_PROXY", "http://proxy.internal:99999")
    assert vivy_browse._proxy_config() is None


def test_open_page_closes_context_and_browser_on_exception(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    vivy_browse, state = _install_playwright_stub()
    monkeypatch.delenv("HTTPS_PROXY", raising=False)
    monkeypatch.delenv("HTTP_PROXY", raising=False)

    with pytest.raises(RuntimeError, match="boom"), vivy_browse.open_page("https://example.com"):
        raise RuntimeError("boom")

    assert state["ctx_closed"] is True
    assert state["browser_closed"] is True
    launch_args = state["launch_kwargs"]["args"]
    assert "--disable-extensions" in launch_args
    assert "--disable-background-networking" in launch_args
    assert "--mute-audio" in launch_args


def test_fetch_text_forwards_options_and_creates_screenshot_parent(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    vivy_browse, state = _install_playwright_stub()
    monkeypatch.delenv("HTTPS_PROXY", raising=False)
    monkeypatch.delenv("HTTP_PROXY", raising=False)

    shot = tmp_path / "nested" / "dir" / "shot.png"
    res = vivy_browse.fetch_text(
        "https://example.com",
        screenshot=str(shot),
        wait_ms=250,
        max_chars=5,
        timeout_ms=12_000,
        wait_until="networkidle",
        width=800,
        height=600,
        full_page=True,
    )
    assert res == {
        "url": "https://example.com/final",
        "title": "Example Title",
        "text": "Hello",
        "truncated": True,
    }
    assert shot.is_file()
    assert state["context_kwargs"]["viewport"] == {"width": 800, "height": 600}
    assert state["goto_calls"] == [
        {"url": "https://example.com", "wait_until": "networkidle", "timeout": 12_000}
    ]
    assert state["screenshot_calls"] == [{"path": str(shot), "full_page": True}]
