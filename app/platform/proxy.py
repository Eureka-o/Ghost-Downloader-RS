from __future__ import annotations

import os
import re
import sys

from loguru import logger


def _getProxiesEnvironment() -> dict[str, str]:
    # Mirrors urllib.request.getproxies_environment without pulling in urllib.request/ssl.
    proxies: dict[str, str] = {}
    entries: list[tuple[str, str, str]] = []
    for name, value in os.environ.items():
        if len(name) > 5 and name[-6] == "_" and name[-5:].lower() == "proxy":
            key = name[:-6].lower()
            entries.append((name, value, key))
            if value:
                proxies[key] = value
    if "REQUEST_METHOD" in os.environ:
        proxies.pop("http", None)
    for name, value, key in entries:
        if name[-6:] == "_proxy":
            if value:
                proxies[key] = value
            else:
                proxies.pop(key, None)
    return proxies

# Windows 的 https=host:port 是 HTTP CONNECT 代理，未指定版本的系统 SOCKS 默认由代理端解析 DNS
PROXY_KEYS = (("http", "http"), ("https", "http"), ("all", "http"), ("socks", "socks5h"))


def parseWindowsProxyServer(raw: str) -> dict[str, str]:
    raw = raw.strip(" ;")
    if not raw:
        return {}
    if "=" not in raw:
        return {"http": raw}
    proxies: dict[str, str] = {}
    for entry in re.split(r"[;\s]+", raw):
        if "=" not in entry:
            continue
        key, address = entry.split("=", 1)
        if key and address:
            proxies[key.lower()] = address
    return proxies


def loadSystemProxies() -> tuple[str, ...]:
    raw = _getProxiesEnvironment()
    # getproxies_environment 会把 NO_PROXY 放入 raw["no"]，不能直接判断 bool(raw)
    if not any(raw.get(key, "").strip() for key, _ in PROXY_KEYS):
        raw = {}
        if sys.platform == "darwin":
            try:
                from _scproxy import _get_proxies

                raw = _get_proxies()
                # CPython _scproxy.c 把 SOCKS 代理也硬编码写成 http://host:port
                if socks := raw.get("socks"):
                    raw["socks"] = socks.removeprefix("http://")
            except Exception as e:
                logger.debug("读取 macOS 系统代理失败: {}", e)
        elif sys.platform == "win32":
            try:
                import winreg

                with winreg.OpenKey(
                    winreg.HKEY_CURRENT_USER,
                    r"Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                ) as key:
                    if winreg.QueryValueEx(key, "ProxyEnable")[0]:
                        raw = parseWindowsProxyServer(str(winreg.QueryValueEx(key, "ProxyServer")[0]))
            except (OSError, ValueError, TypeError, ImportError) as e:
                logger.debug("读取 Windows 系统代理失败: {}", e)

    seen: dict[str, None] = {}
    for key, defaultScheme in PROXY_KEYS:
        value = raw.get(key, "").strip()
        if not value:
            continue
        if "://" not in value:
            url = f"{defaultScheme}://{value}"
        else:
            scheme, rest = value.split("://", 1)
            scheme = scheme.lower()
            url = f"socks5h://{rest}" if scheme == "socks" else f"{scheme}://{rest}"
        seen[url] = None
    return tuple(seen)
