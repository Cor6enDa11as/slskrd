#!/usr/bin/env python3
"""Порог покрытия ПО ФАЙЛАМ, а не только по всему `src/`.

Зачем: общий порог (58 % в CI) усредняет `main.rs` с его 0 % и `api.rs`, где
живёт весь HTTP-слой. Правка может уронить `api.rs` с 29 % до 20 % и остаться
зелёной, потому что соседний `webauth.rs` покрыт на 88 %. Этот скрипт держит
порог на каждый файл отдельно и переводит «среднее по больнице» в «не хуже,
чем было» для тех файлов, где баги и находились.

Использование:
    python3 scripts/coverage-floor.py --lcov lcov.info \\
        --floor src/api.rs=29 --floor src/state.rs=90

    python3 scripts/coverage-floor.py --self-test   # проверка самого скрипта

Порог — это НЕ цель, а нижняя граница: значение ставят по фактическому
покрытию (целая часть процента), чтобы гейт ловил падение, а не требовал
героизма в каждом PR. Файл, которого нет в lcov, — это тоже провал: иначе
переименование/удаление файла молча снимало бы с него порог.

Зависимостей нет: только python3 stdlib (CI не ставит пакеты для этого шага).
"""

from __future__ import annotations

import argparse
import math
import sys
from dataclasses import dataclass, field
from typing import Dict, List, Optional, Tuple

# Строки lcov, которые нас интересуют:
#   SF:<путь>                        — начало записи о файле;
#   DA:<номер строки>,<попадания>[,<checksum>] — покрытие одной строки;
#   end_of_record                    — конец записи.
# TN:/FN:/FNDA:/BRDA: и прочее игнорируются: меряем именно СТРОКИ (как
# `--fail-under-lines` в CI, иначе два порога считали бы разное).


@dataclass
class FileCoverage:
    path: str
    # номер строки -> попадания; словарь, а не список, потому что lcov может
    # отдать файл несколькими записями (один и тот же `src/api.rs` компилируется
    # и в библиотеку, и в тестовую копию через `#[path]`).
    lines: Dict[int, int] = field(default_factory=dict)

    def add(self, line: int, hits: int) -> None:
        # Одна и та же строка из двух записей: берём максимум, а не сумму.
        # Сумма удвоила бы и попадания, и общее число строк у копий, а максимум
        # отвечает на вопрос «эта строка исполнялась хоть где-то».
        self.lines[line] = max(self.lines.get(line, 0), hits)

    @property
    def total(self) -> int:
        return len(self.lines)

    @property
    def hit(self) -> int:
        return sum(1 for hits in self.lines.values() if hits > 0)

    @property
    def percent(self) -> float:
        return 100.0 * self.hit / self.total if self.total else 0.0


def normalize_path(path: str) -> str:
    """Свести путь lcov к одному написанию.

    ⛔ В отчёте живут копии продакшн-кода, которые `http_lifecycle` компилирует
    через `#[path]`: путь такой копии — `…/tests/../src/api.rs`. Без
    нормализации один и тот же файл давал два разных ключа (и два кандидата на
    порог `src/api.rs`), а «первый суффиксный матч» мог оказаться копией.
    """
    parts: List[str] = []
    for part in path.replace("\\", "/").split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            if parts:
                parts.pop()
            continue
        parts.append(part)
    return "/" + "/".join(parts)


def parse_lcov(text: str) -> Dict[str, FileCoverage]:
    """Разбор lcov в словарь файлов. Битые строки не валят разбор: запись о
    файле без `DA:` просто останется пустой и будет видна как 0/0."""
    files: Dict[str, FileCoverage] = {}
    current: Optional[FileCoverage] = None
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("SF:"):
            path = normalize_path(line[len("SF:"):])
            current = files.setdefault(path, FileCoverage(path))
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


class AmbiguousPath(SystemExit):
    """Суффикс совпал с несколькими файлами lcov — порог не привязать молча."""

    def __init__(self, wanted: str, candidates: List[str]) -> None:
        super().__init__(
            f"--floor {wanted}: неоднозначно, кандидаты: {', '.join(candidates)}"
        )
        self.candidates = candidates


def match_path(files: Dict[str, FileCoverage], wanted: str) -> Optional[FileCoverage]:
    """Найти файл из `--floor` среди путей lcov.

    В CI lcov пишет абсолютные пути (`/home/runner/work/.../src/api.rs`), а в
    аргументах человек пишет `src/api.rs`. Поэтому сравниваем и целиком, и по
    суффиксу; суффикс начинается со `/`, чтобы `api.rs` не совпал с
    `not_api.rs`. ⛔ Раньше при нескольких совпадениях молча брался первый:
    порог мог привязаться к vendored-двойнику и маскировать падение целевого
    файла. Теперь неоднозначность — провал с перечислением кандидатов.
    """
    exact = files.get(normalize_path(wanted))
    if exact is not None:
        return exact
    suffix = "/" + normalize_path(wanted).lstrip("/")
    matches = [cov for path, cov in files.items() if path.endswith(suffix)]
    if not matches:
        return None
    if len(matches) > 1:
        raise AmbiguousPath(wanted, sorted(cov.path for cov in matches))
    return matches[0]


@dataclass
class Floor:
    path: str
    minimum: float


def parse_floors(raw: List[str]) -> List[Floor]:
    floors: List[Floor] = []
    for item in raw:
        if "=" not in item:
            raise SystemExit(f"--floor ожидает ФАЙЛ=ПРОЦЕНТ, получено: {item!r}")
        path, value = item.split("=", 1)
        try:
            minimum = float(value)
        except ValueError:
            raise SystemExit(f"--floor: не число в {item!r}")
        # ⛔ `-5` проходил всегда (`percent >= -5`), `nan` — никогда, но с
        # бессмысленным сообщением: гейт по файлу молча выключался опечаткой.
        if not math.isfinite(minimum) or not 0.0 <= minimum <= 100.0:
            raise SystemExit(f"--floor: порог {value!r} вне 0..100 в {item!r}")
        floors.append(Floor(path.strip(), minimum))
    return floors


def format_table(files: Dict[str, FileCoverage]) -> List[str]:
    # Слабейший файл сверху: таблица читается там, где больно, а не по алфавиту.
    ordered = sorted(files.values(), key=lambda cov: (cov.percent, cov.path))
    # Пути lcov абсолютные (`/home/runner/work/…/src/api.rs`): без отрезания
    # общего префикса имя файла уезжало бы за границу колонки.
    common = ""
    paths = [cov.path for cov in ordered]
    if paths:
        common = paths[0]
        for path in paths[1:]:
            limit = 0
            for left, right in zip(common, path):
                if left != right:
                    break
                limit += 1
            common = common[:limit]

    def short(path: str) -> str:
        tail = path[len(common):].lstrip("/") if common else path
        # Общий префикс мог съесть и каталог (`.../src/`): возвращаем последний
        # каталог, чтобы в таблице было `src/api.rs`, а не безликое `api.rs`.
        if "/" not in tail:
            parts = path.rstrip("/").split("/")
            if len(parts) >= 2:
                tail = f"{parts[-2]}/{parts[-1]}"
        return tail or path

    rows = [f"{'файл':<34}{'строк':>7}{'покрыто':>9}{'%':>7}"]
    for cov in ordered:
        rows.append(f"{short(cov.path)[-34:]:<34}{cov.total:>7}{cov.hit:>9}{cov.percent:>7.1f}")
    total = sum(cov.total for cov in files.values())
    hit = sum(cov.hit for cov in files.values())
    rows.append("")
    rows.append(
        f"итого: {hit}/{total} строк = {100.0 * hit / total:.1f} %"
        if total
        else "итого: в lcov нет ни одной строки"
    )
    return rows


def run(text: str, floors: List[Floor], report_only: bool = False) -> Tuple[int, List[str]]:
    """Возвращает (код возврата, строки вывода). Отдельная функция, чтобы
    `--self-test` проверял ТУ ЖЕ логику, что и CI, не запуская себя повторно."""
    files = parse_lcov(text)
    out = format_table(files)
    out.append("")

    # ⛔ Гейт без порогов возвращал 0 при любом lcov: пропавшие из CI аргументы
    # `--floor` превращали проверку в молчаливый отчёт. Отчёт — отдельный,
    # явный режим, а не побочный эффект пустого списка.
    if not floors and not report_only:
        out.append("порогов не задано: гейт покрытия ничего не проверил")
        return 1, out

    failures: List[str] = []
    for floor in floors:
        try:
            cov = match_path(files, floor.path)
        except AmbiguousPath as ambiguous:
            failures.append(
                f"{floor.path}: путь неоднозначен — {', '.join(ambiguous.candidates)}"
            )
            out.append(
                f"✗ {floor.path:<32} неоднозначный путь ({', '.join(ambiguous.candidates)}),"
                f" порог {floor.minimum:g} %"
            )
            continue
        if cov is None:
            failures.append(f"{floor.path}: файла нет в lcov (порог снят молча — это провал)")
            out.append(f"✗ {floor.path:<32} нет в lcov, порог {floor.minimum:g} %")
            continue
        if cov.total == 0:
            failures.append(f"{floor.path}: в lcov 0 строк, порог {floor.minimum:g} % нечем проверить")
            out.append(f"✗ {floor.path:<32} 0 строк, порог {floor.minimum:g} %")
            continue
        ok = cov.percent + 1e-9 >= floor.minimum
        mark = "✓" if ok else "✗"
        out.append(
            f"{mark} {floor.path:<32} {cov.hit}/{cov.total} = {cov.percent:.1f} %"
            f" (порог {floor.minimum:g} %)"
        )
        if not ok:
            failures.append(
                f"{floor.path}: {cov.percent:.1f} % < порога {floor.minimum:g} %"
            )

    if failures:
        out.append("")
        out.append("ПОКРЫТИЕ УПАЛО:")
        for failure in failures:
            out.append(f"  - {failure}")
        out.append(
            "Порог — это «не хуже, чем было». Если падение осознанное (код удалён"
            " вместе с тестами), порог опускают в PR с обоснованием."
        )
        return 1, out

    out.append("")
    out.append("пороги по файлам соблюдены")
    return 0, out


# --- самопроверка -----------------------------------------------------------

# Синтетический lcov: два файла, у одного часть строк не исполнялась, у другого
# запись повторена (как копия через `#[path]`), третий файл присутствует, но в
# пороги не входит.
SELF_TEST_LCOV = """TN:
SF:/work/src/alpha.rs
DA:10,1
DA:11,1
DA:12,0
DA:13,1
end_of_record
TN:
SF:/work/src/beta.rs
DA:1,1
DA:2,1
end_of_record
TN:
SF:/work/src/gamma.rs
DA:5,0
end_of_record
TN:
SF:/work/src/gamma.rs
DA:5,3
DA:6,0
end_of_record
"""


# ⛔ Копия продакшн-файла через `#[path]` и сам файл — два ключа lcov на один
# и тот же исходник; без нормализации путей порог мог привязаться к копии.
SELF_TEST_DUPLICATE_PATHS = """TN:
SF:/work/tests/../src/api.rs
DA:5,0
DA:6,0
end_of_record
TN:
SF:/work/src/api.rs
DA:5,3
DA:6,0
end_of_record
"""

# Два разных файла с одинаковым хвостом: суффиксный матч обязан провалиться,
# а не молча взять первый.
SELF_TEST_AMBIGUOUS = """TN:
SF:/work/src/api.rs
DA:1,1
end_of_record
TN:
SF:/work/vendor/lib/src/api.rs
DA:1,1
end_of_record
"""


def self_test() -> int:
    """Проверяет разбор, агрегацию дублей, поиск по суффиксу и обе ветки
    (проходит / падает). Если скрипт сломан, CI узнает об этом здесь, а не
    после мержа, когда гейт начнёт пропускать падения."""
    problems: List[str] = []

    def check(name: str, condition: bool, detail: str = "") -> None:
        if condition:
            print(f"  ✓ {name}")
        else:
            problems.append(name)
            print(f"  ✗ {name} {detail}")

    print("самопроверка scripts/coverage-floor.py")

    files = parse_lcov(SELF_TEST_LCOV)
    check("разбор видит 3 файла", len(files) == 3, f"видит {len(files)}")
    alpha = files["/work/src/alpha.rs"]
    check("alpha = 3/4", (alpha.hit, alpha.total) == (3, 4), f"{(alpha.hit, alpha.total)}")
    check("alpha = 75 %", abs(alpha.percent - 75.0) < 1e-9, f"{alpha.percent}")
    # Дубль той же строки: максимум (3), а не сумма (3) и не «первая запись» (0).
    gamma = files["/work/src/gamma.rs"]
    check("дубль SF схлопнут: gamma = 1/2", (gamma.hit, gamma.total) == (1, 2), f"{(gamma.hit, gamma.total)}")

    code, out = run(SELF_TEST_LCOV, [Floor("src/alpha.rs", 75), Floor("src/beta.rs", 100)])
    check("пороги на факте проходят", code == 0, f"код {code}")
    check("в таблице есть итог", any(row.startswith("итого:") for row in out), "\n".join(out))

    code, out = run(SELF_TEST_LCOV, [Floor("src/alpha.rs", 80)])
    check("падение ниже порога ловится", code == 1, f"код {code}")
    check("причина названа", any("alpha.rs: 75.0 % < порога 80" in row for row in out), "\n".join(out))

    code, _ = run(SELF_TEST_LCOV, [Floor("src/absent.rs", 10)])
    check("порог на отсутствующий файл — провал", code == 1, f"код {code}")

    code, out = run(SELF_TEST_LCOV, [Floor("api.rs", 10)])
    check("короткое имя не совпадает с чужим файлом", code == 1, "\n".join(out))

    code, _ = run("TN:\n", [Floor("src/alpha.rs", 1)])
    check("пустой lcov — провал, не «ок»", code == 1, f"код {code}")

    code, out = run(SELF_TEST_LCOV, [])
    check("без порогов — провал, а не молчаливый отчёт", code == 1, f"код {code}")
    check("причина названа", any("порогов не задано" in row for row in out), "\n".join(out))
    code, _ = run(SELF_TEST_LCOV, [], report_only=True)
    check("явный режим отчёта — код 0", code == 0, f"код {code}")

    # ⛔ Один и тот же файл приходил двумя ключами (`…/tests/../src/api.rs` и
    # `…/src/api.rs`), а суффиксный поиск брал первый молча.
    merged = parse_lcov(SELF_TEST_DUPLICATE_PATHS)
    check(
        "копия через `#[path]` схлопнута в один файл",
        list(merged) == ["/work/src/api.rs"],
        f"{list(merged)}",
    )
    check(
        "попадания копий объединены максимумом",
        (merged["/work/src/api.rs"].hit, merged["/work/src/api.rs"].total) == (1, 2),
        f"{(merged['/work/src/api.rs'].hit, merged['/work/src/api.rs'].total)}",
    )
    code, out = run(SELF_TEST_AMBIGUOUS, [Floor("src/api.rs", 10)])
    check("неоднозначный суффикс — провал, не «первый матч»", code == 1, "\n".join(out))
    check(
        "кандидаты перечислены",
        any("/vendor/" in row for row in out),
        "\n".join(out),
    )

    for bad in ("src/api.rs=-5", "src/api.rs=nan", "src/api.rs=101"):
        try:
            parse_floors([bad])
        except SystemExit:
            ok = True
        else:
            ok = False
        check(f"порог вне 0..100 отвергается: {bad}", ok)

    if problems:
        print(f"\nсамопроверка провалена: {len(problems)} проверок")
        return 1
    print("\nсамопроверка пройдена")
    return 0


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Порог покрытия строк по файлам из lcov.info",
    )
    parser.add_argument("--lcov", default="lcov.info", help="путь к lcov (по умолчанию lcov.info)")
    parser.add_argument(
        "--floor",
        action="append",
        default=[],
        metavar="ФАЙЛ=ПРОЦЕНТ",
        help="минимальное покрытие файла, например src/api.rs=29",
    )
    parser.add_argument("--self-test", action="store_true", help="проверить сам скрипт")
    parser.add_argument(
        "--report-only",
        action="store_true",
        help="только показать таблицу, ничего не проверять (без порогов это провал)",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    floors = parse_floors(args.floor)
    try:
        with open(args.lcov, encoding="utf-8", errors="replace") as handle:
            text = handle.read()
    except OSError as error:
        print(f"не читается {args.lcov}: {error}", file=sys.stderr)
        return 2

    code, out = run(text, floors, report_only=args.report_only)
    print("\n".join(out))
    return code


if __name__ == "__main__":
    sys.exit(main())
