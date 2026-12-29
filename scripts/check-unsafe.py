#!/usr/bin/env python3
"""Аудит `unsafe`: каждый блок обязан иметь объяснение и общий счётчик не растёт.

Проверки:
1. Перед каждым `unsafe` (не дальше трёх строк выше) стоит комментарий `// SAFETY:`.
2. Число блоков `unsafe` не превышает BASELINE — новое небезопасное место
   добавляется осознанно, вместе с правкой этой цифры в PR.

Строки `unsafe-inline` в CSP — не код, а директива, поэтому отбрасываются.
"""

from __future__ import annotations

import pathlib
import re
import sys

# Замер 28.12.2026: 19 блоков (slskd_dest 11, partial_identity 7, webauth 1).
# Рост возможен только осознанно — вместе с объяснением в PR.
BASELINE = 19
ALLOWED_DIRS = ("src",)

UNSAFE_RE = re.compile(r"\bunsafe\b")
# `unsafe-inline`, `unsafe-eval` из Content-Security-Policy — не Rust.
NOT_CODE_RE = re.compile(r"unsafe-(inline|eval)")


def sources() -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for root in ALLOWED_DIRS:
        files.extend(sorted(pathlib.Path(root).rglob("*.rs")))
    return files


def main() -> int:
    problems: list[str] = []
    total = 0
    # ⛔ Раньше гейт был зелёным по умолчанию: не тот cwd, пустой каталог или
    # переименованный `src/` — ноль проверенных файлов и exit 0. «Проверять
    # нечего» — это провал проверки, а не успех.
    files = sources()
    if not files:
        print(f"check-unsafe: в {ALLOWED_DIRS} не найдено ни одного .rs — проверять нечего")
        return 1
    for path in files:
        lines = path.read_text(encoding="utf-8").splitlines()
        for index, line in enumerate(lines):
            if not UNSAFE_RE.search(line) or NOT_CODE_RE.search(line):
                continue
            # Комментарии и строки-документация не считаем за блок.
            stripped = line.strip()
            if stripped.startswith("//") or stripped.startswith("///"):
                continue
            total += 1
            window = lines[max(0, index - 3) : index + 1]
            if not any("SAFETY" in line for line in window):
                problems.append(f"{path}:{index + 1}: unsafe без комментария SAFETY")

    if total > BASELINE:
        problems.append(
            f"блоков unsafe стало {total} при бюджете {BASELINE}: "
            "новое небезопасное место требует объяснения и поднятия BASELINE"
        )

    for problem in problems:
        print(f"::error::{problem}")
    print(f"unsafe-блоков: {total} (бюджет {BASELINE})")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
