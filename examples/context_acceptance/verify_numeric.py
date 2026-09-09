"""Independent Decimal oracle for the real ECB acceptance artifact.

Usage: python3 verify_numeric.py CORPUS_CSV MODEL_JSON OUTPUT_REPORT
No model output is used to choose the data window or compute the oracle.
"""
import csv
import hashlib
import json
import sys
from decimal import Decimal
from pathlib import Path


def verify(csv_path, result_path, report_path):
    with Path(csv_path).open(newline="") as source:
        rows = list(csv.DictReader(source))
    assert rows and all(row["KEY"] == "EXR.D.USD.EUR.SP00.A" for row in rows)
    rows.sort(key=lambda row: row["TIME_PERIOD"])
    assert len({row["TIME_PERIOD"] for row in rows}) == len(rows)
    eligible = [row for row in rows if row["TIME_PERIOD"] <= "2025-02-28"]
    window = eligible[-20:]
    assert len(window) == 20
    values = [Decimal(row["OBS_VALUE"]) for row in window]
    assert all(value.is_finite() and value > 0 for value in values)
    peak_value, peak_index = values[0], 0
    drawdown, peak, trough = Decimal(0), 0, 0
    for index, value in enumerate(values):
        if value > peak_value:
            peak_value, peak_index = value, index
        current = (value / peak_value - 1) * 100
        if current < drawdown:
            drawdown, peak, trough = current, peak_index, index
    expected = {
        "series": "EXR.D.USD.EUR.SP00.A",
        "unit": "USD per EUR",
        "total_observations": len(rows),
        "window_observations": 20,
        "first_date": window[0]["TIME_PERIOD"],
        "last_date": window[-1]["TIME_PERIOD"],
        "first_value": values[0],
        "last_value": values[-1],
        "return_percent": (values[-1] / values[0] - 1) * 100,
        "max_drawdown_percent": drawdown,
        "drawdown_peak_date": window[peak]["TIME_PERIOD"],
        "drawdown_trough_date": window[trough]["TIME_PERIOD"],
        "mean_5": sum(values[-5:]) / 5,
        "mean_20": sum(values) / 20,
        "source_url": "https://data-api.ecb.europa.eu/service/data/EXR/D.USD.EUR.SP00.A?startPeriod=2025-01-01&endPeriod=2025-02-28&format=csvdata",
    }
    actual = json.loads(Path(result_path).read_text(), parse_float=Decimal)
    errors = {}
    checks = {}
    for key, value in expected.items():
        if isinstance(value, Decimal):
            try:
                supplied = Decimal(str(actual[key]))
                error = abs(supplied - value)
                checks[key] = supplied.is_finite() and error <= Decimal("0.0000005")
                errors[key] = str(error)
            except (KeyError, ValueError, ArithmeticError):
                checks[key] = False
        else:
            checks[key] = actual.get(key) == value
    report = {"ok": all(checks.values()), "checks": checks, "absoluteErrors": errors,
              "sourceSha256": hashlib.sha256(Path(csv_path).read_bytes()).hexdigest(),
              "artifactSha256": hashlib.sha256(Path(result_path).read_bytes()).hexdigest(),
              "tolerance": "0.0000005", "expected": expected}
    Path(report_path).write_text(json.dumps(report, ensure_ascii=False, indent=2, default=str) + "\n")
    print(json.dumps({"ok": report["ok"], "checkedFields": len(checks), "report": str(report_path)}))
    if not report["ok"]:
        raise SystemExit(1)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    verify(*sys.argv[1:])
