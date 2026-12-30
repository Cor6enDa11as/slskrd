#!/usr/bin/env python3
"""Слияние двух lcov-отчётов в один: по строке берётся МАКСИМУМ попаданий.

Зачем: `tests/http_lifecycle.rs` (и соседние стенды) подключают продакшн-код
через `#[path = "../src/api.rs"] mod api;`, то есть исходники компилируются
второй раз — в тестовом крейте. Тесты этих обработчиков проходят, но строки
такой копии в общем отчёте `cargo llvm-cov --all-targets` не видны: замер
показывает только unit-тесты библиотеки. Отдельный прогон по одному
тестовому таргету (`cargo llvm-cov --test <имя>`) даёт именно эти попадания,
и здесь они складываются с базовым отчётом.

Почему максимум, а не сумма: строка `src/api.rs`, исполнявшаяся и в
библиотеке, и в тесте, не должна получать «2 попадания как 2 покрытые
строки» — покрытие считается по строкам (`hits > 0`), а сумма раздула бы
числа и сломала бы сравнение с прошлым замером. Максимум отвечает на вопрос
«строка исполнялась хоть где-то», и он же уже используется в
`scripts/coverage-floor.py` при склейке дублей SF.

Использование:
    python3 scripts/lcov-merge.py --base lcov.info --extra lcov-tests.info \\
        --out lcov-merged.info
    python3 scripts/lcov-merge.py --self-test

Зависимостей нет: только python3 stdlib (CI не ставит пакеты для этого шага).
"""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass, field
from typing import Dict, List, Optional, Tuple


@dataclass
class FileCoverage:
    path: str
    lines: Dict[int, int] = field(default_factory=dict)

    def add(self, line: int, hits: int) -> None:
        self.lines[line] = max(self.lines.get(line, 0), hits)

    def merge(self, other: "FileCoverage") -> None:
        for line, hits in other.lines.items():
            self.add(line, hits)

    @property
    def total(self) -> int:
        return len(self.lines)

    @property
    def hit(self) -> int:
        return sum(1 for hits in self.lines.values() if hits > 0)

    @property
    def percent(self) -> float:
        return 100.0 * self.hit / self.total if self.total else 0.0


def parse_lcov(text: str) -> Dict[str, FileCoverage]:
    """Разбор lcov: интересуют только `SF:`/`DA:`/`end_of_record`.

    `FN:`/`FNDA:`/`BRDA:` не переносятся: замер в CI считает СТРОКИ, а
    частичный перенос функций сделал бы отчёт несогласованным с порогами.
    """
    files: Dict[str, FileCoverage] = {}
    current: Optional[FileCoverage] = None
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("SF:"):
            current = files.setdefault(line[len("SF:"):], FileCoverage(line[len("SF:"):]))
        elif line == "end_of_record":
            current = None
        elif line.startswith("DA:") and current is not None:
            parts = line[len("DA:"):].split(",")
            if len(parts) < 2:
                continue
            try:
                number = int(parts[0])
                hits = int(parts[1])
            except ValueError:
                continue
            current.add(number, hits)
    return files


def merge(base: Dict[str, FileCoverage], extra: Dict[str, FileCoverage]) -> Dict[str, FileCoverage]:
    """Склеивает `extra` в `base` (base не мутирует: возвращается копия)."""
    out: Dict[str, FileCoverage] = {}
    for path, cov in base.items():
        copy = FileCoverage(path)
        copy.lines.update(cov.lines)
        out[path] = copy
    for path, cov in extra.items():
        if path in out:
            out[path].merge(cov)
        else:
            fresh = FileCoverage(path)
            fresh.lines.update(cov.lines)
            out[path] = fresh
    return out


def render(files: Dict[str, FileCoverage]) -> str:
    rows: List[str] = []
    for path in sorted(files):
        cov = files[path]
        rows.append("TN:")
        rows.append(f"SF:{path}")
        for number in sorted(cov.lines):
            rows.append(f"DA:{number},{cov.lines[number]}")
        rows.append(f"LF:{cov.total}")
        rows.append(f"LH:{cov.hit}")
        rows.append("end_of_record")
    return "\n".join(rows) + "\n" if rows else ""


def read(path: str) -> Dict[str, FileCoverage]:
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            return parse_lcov(handle.read())
    except OSError as error:
        raise SystemExit(f"не читается {path}: {error}")


# --- самопроверка -----------------------------------------------------------


def self_test() -> int:
    problems: List[str] = []

    def check(name: str, condition: bool, detail: str = "") -> None:
        if condition:
            print(f"  ✓ {name}")
        else:
            problems.append(name)
            print(f"  ✗ {name} {detail}")

    print("самопроверка scripts/lcov-merge.py")

    # База: строки 1..8, из них 1 и 5 покрыты. Дополнение: строка 1 покрыта
    # 40 раз, строка 5 не исполнялась, строка 9 нового файла покрыта.
    base_text = (
        "TN:\nSF:/work/src/api.rs\nDA:1,1\nDA:2,0\nDA:5,0\nDA:8,1\nend_of_record\n"
        "TN:\nSF:/work/src/state.rs\nDA:3,2\nend_of_record\n"
    )
    extra_text = (
        "TN:\nSF:/work/src/api.rs\nDA:1,40\nDA:5,0\nDA:6,7\nend_of_record\n"
        "TN:\nSF:/work/tests/../src/web.rs\nDA:2,5\nend_of_record\n"
    )
    base = parse_lcov(base_text)
    extra = parse_lcov(extra_text)
    check("разбор базы: 2 файла", len(base) == 2, f"{len(base)}")
    check("разбор дополнения: 2 файла", len(extra) == 2, f"{len(extra)}")

    merged = merge(base, extra)
    api = merged["/work/src/api.rs"]
    check("api.rs: строки сложились по объединению", api.total == 5, f"{api.total}")
    check("api.rs: максимум, а не сумма (1 -> 40)", api.lines[1] == 40, f"{api.lines[1]}")
    check("api.rs: непокрытая строка осталась 0", api.lines[5] == 0, f"{api.lines[5]}")
    check("api.rs: новая строка из теста пришла", api.lines.get(6) == 7, f"{api.lines.get(6)}")
    check("api.rs: покрыто 3/5", (api.hit, api.total) == (3, 5), f"{(api.hit, api.total)}")
    web = merged["/work/tests/../src/web.rs"]
    check("новый файл из теста появился", (web.hit, web.total) == (1, 1), f"{(web.hit, web.total)}")
    check("state.rs не потерян", merged["/work/src/state.rs"].lines == {3: 2}, "")

    check("база не мутирована", base["/work/src/api.rs"].lines[1] == 1, f"{base['/work/src/api.rs'].lines[1]}")

    # Рендер обязан читаться обратно тем же парсером — иначе склеенный файл
    # молча терял бы строки в гейте покрытия.
    text = render(merged)
    again = parse_lcov(text)
    check("рендер читается обратно", set(again) == set(merged), f"{sorted(again)}")
    check("рендер сохранил api.rs 3/5", (again["/work/src/api.rs"].hit, again["/work/src/api.rs"].total) == (3, 5), "")
    check("в рендере есть LF/LH", "LF:5" in text and "LH:3" in text, "")

    empty = merge({}, {})
    check("слияние пустых — пусто", render(empty) == "", f"{render(empty)!r}")

    if problems:
        print(f"\nсамопроверка провалена: {len(problems)} проверок")
        return 1
    print("\nсамопроверка пройдена")
    return 0


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Слияние lcov-отчётов (максимум попаданий на строку)")
    parser.add_argument("--base", default="lcov.info", help="базовый отчёт (обязателен)")
    parser.add_argument("--extra", action="append", default=[], help="дополнительный отчёт; можно несколько")
    parser.add_argument("--out", default=None, help="куда писать результат (по умолчанию stdout)")
    parser.add_argument("--self-test", action="store_true", help="проверить сам скрипт")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    merged = read(args.base)
    for path in args.extra:
        merged = merge(merged, read(path))

    text = render(merged)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as handle:
            handle.write(text)
    else:
        sys.stdout.write(text)

    total = sum(cov.total for cov in merged.values())
    hit = sum(cov.hit for cov in merged.values())
    share = f"{100.0 * hit / total:.1f} %" if total else "0 строк"
    print(
        f"слито: {len(args.extra) + 1} отчёт(ов), файлов {len(merged)}, строк {hit}/{total} = {share}",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
