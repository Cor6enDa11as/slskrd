#!/usr/bin/env python3
"""Аудит `unsafe`: каждый блок обязан иметь объяснение и общий счётчик не растёт.

Проверки:
1. Перед каждым `unsafe {` стоит комментарий `// SAFETY:` — на той же строке
   или на ближайшей непустой выше.
2. Число блоков `unsafe {` не превышает BASELINE — новое небезопасное место
   добавляется осознанно, вместе с правкой этой цифры в PR.

⛔ Раньше проверка была слабее и в обе стороны: `unsafe-inline` в строке CSP
отбрасывал ВСЮ строку (и спрятанный в ней `unsafe {}` не считался), SAFETY
искался подстрокой в окне из четырёх строк (один комментарий прикрывал три
блока), а «блоков» на деле считались строки со словом `unsafe`. Теперь
считаются именно `unsafe {` (и `unsafe fn`/`impl` отдельно), строки и
комментарии вырезаются до поиска, а SAFETY должен быть рядом с блоком.
"""

from __future__ import annotations

import pathlib
import re
import sys

# Замер 28.12.2026: 19 блоков (slskd_dest 11, partial_identity 7, webauth 1).
# Рост возможен только осознанно — вместе с объяснением в PR.
BASELINE = 19
ALLOWED_DIRS = ("src",)
# Каталоги, которые тоже компилируются в продукт.
EXTRA_ROOTS = ("build.rs", "tests", "benches", "examples")

BLOCK_RE = re.compile(r"\bunsafe\s*\{")
DECL_RE = re.compile(r"\bunsafe\s+(fn|impl|trait)\b")
SAFETY_RE = re.compile(r"//\s*SAFETY:\s*\S")


def strip_code(line: str) -> str:
    """Убрать строковый литерал и строчный комментарий из строки.

    ⛔ `unsafe-inline` живёт в строке CSP: отбрасывать всю строку нельзя —
    вместе с ним исчезал и настоящий `unsafe {}` на той же строке.
    """
    out = []
    index = 0
    while index < len(line):
        char = line[index]
        if char == "/" and line.startswith("//", index):
            break
        if char == '"':
            index += 1
            while index < len(line):
                if line[index] == "\\":
                    index += 2
                    continue
                if line[index] == '"':
                    index += 1
                    break
                index += 1
            out.append('""')
            continue
        out.append(char)
        index += 1
    return "".join(out)


def sources() -> list[pathlib.Path]:
    repo = pathlib.Path(__file__).resolve().parent.parent
    files: list[pathlib.Path] = []
    for root in ALLOWED_DIRS:
        directory = repo / root
        if not directory.is_dir():
            continue
        files.extend(sorted(directory.rglob("*.rs")))
    for extra in EXTRA_ROOTS:
        target = repo / extra
        if target.is_file():
            files.append(target)
        elif target.is_dir():
            files.extend(sorted(target.rglob("*.rs")))
    return files


def safety_above(lines: list[str], index: int) -> bool:
    """`// SAFETY:` на этой строке или в блоке комментариев прямо над ней.

    Объяснение часто занимает несколько строк подряд — идём вверх, пока
    встречаем комментарии, и ищем SAFETY в любом из них.
    """
    if SAFETY_RE.search(lines[index]):
        return True
    probe = index - 1
    while probe >= 0:
        candidate = lines[probe].strip()
        if not candidate:
            probe -= 1
            continue
        if not candidate.startswith("//"):
            return False
        if SAFETY_RE.search(candidate):
            return True
        probe -= 1
    return False


def main() -> int:
    problems: list[str] = []
    blocks = 0
    declarations = 0
    # Бюджет считается по продукту (`src`): тесты и примеры тоже требуют
    # SAFETY, но в бюджет не входят — иначе любая тестовая обвязка с libc
    # требовала бы поднимать планку.
    product = 0
    files = sources()
    if not files:
        print(f"check-unsafe: в {ALLOWED_DIRS} не найдено ни одного .rs — проверять нечего")
        return 1
    for path in files:
        lines = path.read_text(encoding="utf-8").splitlines()
        for index, line in enumerate(lines):
            code = strip_code(line)
            found = len(BLOCK_RE.findall(code))
            if found:
                blocks += found
                if "/src/" in str(path) or path.parent.name == "src":
                    product += found
                if not safety_above(lines, index):
                    problems.append(f"{path}:{index + 1}: unsafe-блок без комментария SAFETY")
            declarations += len(DECL_RE.findall(code))

    if product + declarations > BASELINE:
        problems.append(
            f"блоков unsafe стало {product + declarations} при бюджете {BASELINE}: "
            "новое небезопасное место требует объяснения и поднятия BASELINE"
        )

    for problem in problems:
        print(f"::error::{problem}")
    print(
        f"unsafe-блоков в src: {product + declarations} (бюджет {BASELINE}), "
        f"всего с тестами: {blocks + declarations}, файлов: {len(files)}"
    )
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
