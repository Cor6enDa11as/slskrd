#!/usr/bin/env python3
"""Fail when docs/openapi.json drifts from the axum routes in src/api.rs.

Only the Python standard library is used. Run from anywhere:

    python3 scripts/openapi-drift.py

Exit code 0 — the spec covers exactly the same (path, method) pairs as the
router; 1 — a route is missing from the spec, the spec documents a route that
does not exist, or the source/spec cannot be parsed.
"""

import json
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
API_SOURCE = REPO / "src" / "api.rs"
SPEC = REPO / "docs" / "openapi.json"
MANIFEST = REPO / "Cargo.toml"

HTTP_METHODS = {"get", "post", "put", "patch", "delete", "head", "options", "trace"}
ROUTE_RE = re.compile(r'\.route\(\s*"([^"]+)"')
METHOD_RE = re.compile(r"(?<![A-Za-z0-9_])(get|post|put|patch|delete|head|options|trace)\s*\(")
STOP_RE = re.compile(r"\.with_state\s*\(|\.layer\s*\(|\.merge\s*\(|;")
PARAM_RE = re.compile(r":([A-Za-z_][A-Za-z0-9_]*)")


def skip_string(source, index):
    """Вернуть позицию сразу за закрывающей кавычкой обычной строки."""
    index += 1
    while index < len(source):
        if source[index] == "\\":
            index += 2
            continue
        if source[index] == "\"":
            return index + 1
        index += 1
    return index


def skip_raw_string(source, index):
    """`r\"…\"` и `r#\"…\"#` — вернуть позицию за закрывающими решётками."""
    index += 1
    hashes = 0
    while index < len(source) and source[index] == "#":
        hashes += 1
        index += 1
    if index >= len(source) or source[index] != "\"":
        return index
    closing = "\"" + "#" * hashes
    end = source.find(closing, index + 1)
    return len(source) if end < 0 else end + len(closing)


def strip_test_modules(source):
    """Drop `#[cfg(test)] mod … { … }` blocks so test routers do not count."""
    while True:
        match = re.search(r"#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+\s*\{", source)
        if not match:
            return source
        index = match.end() - 1
        depth = 0
        end = index
        while end < len(source):
            char = source[end]
            # ⛔ Считать скобки по сырому тексту нельзя: `}` в строковом
            # литерале или в комментарии внутри тестового модуля сбивал
            # глубину, и гейт либо резал модуль не там, либо падал
            # «unbalanced braces» на корректном коде.
            if char == "/" and source.startswith("//", end):
                newline = source.find("\n", end)
                end = len(source) if newline < 0 else newline
                continue
            if char == "\"":
                end = skip_string(source, end)
                continue
            if char == "r" and source.startswith("r\"", end):
                end = skip_raw_string(source, end)
                continue
            if char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
                if depth == 0:
                    break
            end += 1
        else:
            raise ValueError("unbalanced braces in #[cfg(test)] module")
        source = source[: match.start()] + source[end + 1:]


def normalize(path):
    """axum `:param` и OpenAPI `{param}` → единая форма `{}`.

    ⛔ Сравнивать имена параметров буквально нельзя: переименование `:id` в
    `:user_id` не меняет API, а гейт краснел. Форма пути важнее имени.
    """
    path = PARAM_RE.sub(r"{\1}", path)
    return re.sub(r"\{[^/}]+\}", "{}", path)


def code_routes(source):
    source = strip_test_modules(source)
    matches = list(ROUTE_RE.finditer(source))
    # ⛔ `.route(P, get(h))` с путём-константой ROUTE_RE не видит вовсе, и
    # маршрут молча исчезал из сравнения — гейт оставался зелёным при
    # незадокументированном эндпоинте. Считаем вызовы и падаем на неразобранных.
    calls = len(re.findall(r"\.route\s*\(", source))
    if calls > len(matches):
        raise ValueError(
            f"{calls - len(matches)} из {calls} вызовов .route( не разобраны: "
            "путь должен быть строковым литералом — иначе маршрут не проверяется"
        )
    routes = set()
    for position, match in enumerate(matches):
        path = normalize(match.group(1))
        end = matches[position + 1].start() if position + 1 < len(matches) else len(source)
        tail = source[match.end():end]
        stop = STOP_RE.search(tail)
        if stop:
            tail = tail[: stop.start()]
        methods = set(METHOD_RE.findall(tail))
        if not methods:
            raise ValueError(f"no HTTP method found for route {path!r}")
        for method in methods:
            routes.add((path, method))
    return routes


def spec_routes(spec):
    routes = set()
    for path, item in spec.get("paths", {}).items():
        if not isinstance(item, dict):
            continue
        for key in item:
            if key.lower() in HTTP_METHODS:
                routes.add((normalize(path), key.lower()))
    return routes


def cargo_version(text):
    """Return `version = "…"` from the `[package]` section, without a TOML parser."""
    in_package = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            in_package = stripped == "[package]"
            continue
        if not in_package:
            continue
        match = re.match(r'version\s*=\s*"([^"]+)"', stripped)
        if match:
            return match.group(1)
    raise ValueError("no version in [package]")


def main():
    if not API_SOURCE.is_file():
        print(f"openapi drift: source not found: {API_SOURCE}", file=sys.stderr)
        return 1
    if not SPEC.is_file():
        print(f"openapi drift: spec not found: {SPEC}", file=sys.stderr)
        return 1
    try:
        source_routes = code_routes(API_SOURCE.read_text(encoding="utf-8"))
    except ValueError as error:
        print(f"openapi drift: cannot parse {API_SOURCE}: {error}", file=sys.stderr)
        return 1
    try:
        spec = json.loads(SPEC.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        print(f"openapi drift: invalid JSON in {SPEC}: {error}", file=sys.stderr)
        return 1

    if not source_routes:
        print("openapi drift: no routes parsed from src/api.rs", file=sys.stderr)
        return 1

    documented = spec_routes(spec)
    missing = sorted(source_routes - documented)
    extra = sorted(documented - source_routes)

    if missing or extra:
        print("openapi drift: docs/openapi.json does not match src/api.rs")
        for path, method in missing:
            print(f"  missing from spec (in code): {method.upper():6} {path}")
        for path, method in extra:
            print(f"  extra in spec (not in code): {method.upper():6} {path}")
        print(
            f"code: {len(source_routes)} pairs / {len({p for p, _ in source_routes})} paths; "
            f"spec: {len(documented)} pairs / {len(spec.get('paths', {}))} paths"
        )
        return 1

    if not MANIFEST.is_file():
        print(f"openapi drift: manifest not found: {MANIFEST}", file=sys.stderr)
        return 1
    try:
        manifest_version = cargo_version(MANIFEST.read_text(encoding="utf-8"))
    except ValueError as error:
        print(f"openapi drift: cannot parse {MANIFEST}: {error}", file=sys.stderr)
        return 1

    spec_version = spec.get("info", {}).get("version")
    if spec_version != manifest_version:
        print(f"openapi drift: info.version {spec_version} != Cargo.toml {manifest_version}")
        print(f"  docs/openapi.json info.version: {spec_version}")
        print(f"  Cargo.toml [package] version: {manifest_version}")
        return 1

    paths = len({path for path, _ in source_routes})
    print(f"openapi drift: OK — {paths} paths, {len(source_routes)} (path, method) pairs match")
    return 0


if __name__ == "__main__":
    sys.exit(main())
