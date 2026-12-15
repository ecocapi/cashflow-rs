"""Generate the shared synthetic portfolio for the final sprint benchmark."""

import argparse
import calendar
import csv
import json
from collections import Counter
from pathlib import Path

REPORT = "2022-08-31"
FIELDS = (
    "report_dttm discriminator deal_id currency_id start_principal_amt current_principal_amt "
    "deal_dttm maturity_dttm rate_type_cd interest_rate base_indicator "
    "interest_payment_rule_start_dttm interest_payment_rule_period_cd "
    "regular_payment_rule_start_dttm regular_payment_rule_period_cd "
    "repricing_rule_start_dttm repricing_rule_period_cd day_convention_cd accrued_interest "
    "behavior_model_cd prepayment_rate_monthly prepayment_mode prepayment_models "
    "sub_rate_type_cd sub_interest_rate sub_payment_rule_start_dttm sub_payment_rule_period_cd"
).split()


def month_end(months):
    year, month = divmod(2022 * 12 + 7 + months, 12)
    month += 1
    return f"{year:04d}-{month:02d}-{calendar.monthrange(year, month)[1]:02d}"


def decimal_bp(value):
    return f"{value // 10000}.{value % 10000:04d}"


def deals(count):
    for i in range(count):
        block, slot = divmod(i, 25)
        if slot < 15:
            kind = "ANN"
            months = 360 if slot < 6 else 1 + (9 * block + slot - 6) % 359
        elif slot < 20:
            kind, months = "SIMPLE", 1 + (5 * block + slot - 15) % 360
        else:
            kind, months = "RGM", 1 + (5 * block + slot - 20) % 360

        pay_date = f"2022-09-{5 + (i * 13 + block) % 22:02d}"
        floating = i % 4 == 0
        amount = 100_000 + (i * 7919) % 9_900_000
        row = dict(
            report_dttm=REPORT, deal_dttm=REPORT, maturity_dttm=month_end(months),
            discriminator=kind, deal_id=i + 1, currency_id="RUB",
            start_principal_amt=amount, current_principal_amt=amount,
            day_convention_cd="ACT/365", accrued_interest=0,
            rate_type_cd="FLOAT" if floating else "FIXED",
            interest_rate=decimal_bp(80 + i % 251 if floating else 480 + i % 831),
            interest_payment_rule_start_dttm=pay_date, interest_payment_rule_period_cd="1M",
        )
        if kind != "SIMPLE":
            row.update(regular_payment_rule_start_dttm=pay_date, regular_payment_rule_period_cd="1M")
        if floating:
            row.update(base_indicator="CBKEY1M", repricing_rule_start_dttm=pay_date,
                       repricing_rule_period_cd="1M")
        if kind == "ANN":
            monthly_rate = decimal_bp(20 + (i * 17) % 101)
            row["prepayment_mode"] = "reduce_term" if i % 2 == 0 else "reduce_payment"
            if i % 7 == 0:
                row["prepayment_models"] = json.dumps([{
                    "code": "RATE_SENSITIVE", "monthly_rate": float(monthly_rate),
                    "parameters": {"reference_rate": 0.1, "sensitivity": 0.1},
                }], separators=(",", ":"))
            else:
                row.update(behavior_model_cd="CONSTANT", prepayment_rate_monthly=monthly_rate)
            if i % 5 == 0:
                row.update(sub_rate_type_cd="FIXED", sub_interest_rate=decimal_bp(40 + i % 111),
                           sub_payment_rule_start_dttm=pay_date, sub_payment_rule_period_cd="1M")
        yield row, months


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--count", type=int, default=1_500_000, help="Positive multiple of 25")
    args = parser.parse_args()
    if args.count <= 0 or args.count % 25:
        parser.error("--count must be a positive multiple of 25")
    args.output.parent.mkdir(exist_ok=True, parents=True)
    counts = Counter()
    long_ann = 0
    with args.output.open("x", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, FIELDS, delimiter=";", lineterminator="\n")
        writer.writeheader()
        for row, months in deals(args.count):
            writer.writerow(row)
            counts[row["discriminator"]] += 1
            long_ann += row["discriminator"] == "ANN" and months == 360
    print(f"{args.output}: ANN={counts['ANN']} (30 years={long_ann}), "
          f"SIMPLE={counts['SIMPLE']}, RGM={counts['RGM']}, total={args.count}")


if __name__ == "__main__":
    main()
