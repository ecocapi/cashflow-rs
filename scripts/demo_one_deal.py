"""Show how changing one deal affects its cash flows and NPV."""

import argparse
import csv
import json
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]


def show(title, deal, port):
    curves = [
        dict(scenario=name, curve_date=deal["report_dttm"], currency=deal["currency_id"],
             points=[dict(tenor_days=365, zero_rate_percent=rate)])
        for name, rate in [("BASE", 8.0), ("PARALLEL_UP", 11.0)]
    ]
    request = Request(
        f"http://127.0.0.1:{port}/api/v1/valuations",
        json.dumps(dict(deals=[deal], curves=curves, include_cashflows=True)).encode(),
        {"Content-Type": "application/json"},
    )
    try:
        with urlopen(request, timeout=10) as response:
            result = json.load(response)
    except HTTPError as e:
        raise SystemExit(f"API error {e.code}: {e.read().decode()}") from e
    except URLError as e:
        raise SystemExit(f"Запустите локальный cfcalc-api на порту {port}: {e.reason}") from e
    if result["rejected_total"]:
        raise SystemExit(f"Сделка отклонена: {result['rejected'][0]['error']}")
    item = result["deals"][0]
    scenarios = item["scenarios"]
    for entry in scenarios:
        if "error" in entry:
            raise SystemExit(f"{entry['scenario']}: {entry['error']}")
    print(f"\n{title} | сделка {item['deal_id']}")
    for warning in item["warnings"]:
        print(f"Предупреждение {warning['code']}: {warning['message']}")
    for entry in scenarios:
        print(f"{entry['scenario']}: NPV={entry['summary']['npv']:.2f}  "
              f"ΔNPV к BASE={entry['delta_npv']:+.2f}")
    print(f"{'Дата':12} {'Событие':14} {'Тело':>10} {'Проценты':>10} {'Остаток':>10}")
    for flow in scenarios[0]["cashflows"]:
        print(f"{flow['date']:12} {flow['event_type']:14} {flow['principal']:10.2f} "
              f"{flow['interest']:10.2f} {flow['balance_after']:10.2f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--csv", type=Path, default=ROOT / "data/control_deals.csv")
    parser.add_argument("--deal-id", default="10001")
    parser.add_argument("--port", type=int, default=8080)
    parser.add_argument("--set", dest="edits", metavar="FIELD=VALUE", action="append")
    args = parser.parse_args()
    if not 1 <= args.port <= 65535:
        parser.error("--port must be in 1..65535")
    with args.csv.open(encoding="utf-8-sig", newline="") as stream:
        row = next((r for r in csv.DictReader(stream, delimiter=";")
                    if r["deal_id"] == args.deal_id), None)
    if row is None:
        parser.error(f"deal_id={args.deal_id} not found")
    changed = row.copy()
    for edit in args.edits or ["prepayment_rate_monthly=0.01"]:
        field, sep, value = edit.partition("=")
        if not sep or field not in row or field == "deal_id":
            parser.error(f"укажите поле CSV, кроме deal_id, в формате FIELD=VALUE: {edit}")
        changed[field] = value
        print(f"{field}: {row[field]} -> {value}")
    show("ДО", row, args.port)
    show("ПОСЛЕ", changed, args.port)


if __name__ == "__main__":
    main()
