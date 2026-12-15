import csv
import io
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import date
from decimal import Decimal
from pathlib import Path

from compare_reference import aggregate, compare


class ReferenceTests(unittest.TestCase):
    def check_report(self, expected, actual):
        with tempfile.TemporaryDirectory() as work:
            full, first = Path(work) / "all", Path(work) / "first"
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                different = compare(expected, actual, Decimal(".01"), full, Decimal(".0000005"), first)
            def read(path):
                with path.open(encoding="utf-8") as f:
                    return list(csv.DictReader(f, delimiter=";"))
            details = read(full)
            self.assertEqual(different, bool(details))
            return details, read(first)

    def test_rates_by_leg_and_rounding(self):
        ref = dict(deal_id="1", payment_dttm="01.01.2024", payment_amt="0",
                   in_principal_amt="100", out_principal_amt="100",
                   new_interest_rate="0", new_sub_rate="-0.000052")
        cli = dict(deal_id="1", cashflow_date="2024-01-01", total_cf="0",
                   balance_before="100", balance_after="100")
        expected = aggregate([dict(ref, payment_type=k) for k in ("repricing", "sub_repricing")], True, {1})
        actual = aggregate([dict(cli, event_type="REPRICING", repricing_rate=".0000005"),
                            dict(cli, event_type="sub_repricing", repricing_rate="0")], False, {1})
        details, first = self.check_report(expected, actual)
        self.assertEqual(details, first)
        self.assertEqual([(r["event_type"], r["fields"]) for r in details], [("sub_repricing", "rate")])
        self.assertEqual(details[0]["expected_rate"], "-0.000052")

    def test_unknown_rate_is_not_zero(self):
        key = (3, date(2024, 1, 1), "REPRICING")
        details, _ = self.check_report({key: (0, 100, 100, None)}, {key: (0, 100, 100, 0)})
        self.assertEqual(details[0]["fields"], "rate_unavailable")

    def test_first_date_and_independent_links(self):
        d1, d2, d3, d4 = [date(2024, 1, n) for n in range(1, 5)]
        expected = {(1, d1, "PREPAYMENT"): (10, 100, 90, None),
                    (1, d1, "REPRICING"): (0, 90, 90, Decimal(".08")),
                    (1, d2, "INTEREST"): (5, 90, 90, None),
                    (1, d2, "sub_payment"): (2, 90, 90, None),
                    (1, d3, "REPRICING"): (0, 90, 90, Decimal(".09")),
                    (1, d4, "INTEREST"): (5, 90, 90, None)}
        actual = {(1, d1, "REPRICING"): (0, 100, 100, Decimal(".09")),
                  (1, d2, "INTEREST"): (6, 100, 100, None),
                  (1, d2, "sub_payment"): (3, 100, 100, None),
                  (1, d3, "REPRICING"): expected[1, d3, "REPRICING"],
                  (1, d4, "INTEREST"): (6, 90, 90, None),
                  (2, d4, "INTEREST"): (6, 90, 90, None)}
        details, first = self.check_report(expected, actual)
        self.assertEqual([r["difference"] for r in first], ["missing", "value", "extra"])
        self.assertEqual(details[2]["prior_balance_difference"], str(d1))
        self.assertEqual(details[2]["prior_rate_difference"], str(d1))
        self.assertEqual(details[3]["prior_rate_difference"], "")
        self.assertEqual(details[4]["prior_rate_difference"], "")
        self.assertEqual(details[4]["stage"], "later")
        self.assertEqual(self.check_report(actual, actual), ([], []))


if __name__ == "__main__":
    unittest.main()
