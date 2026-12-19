import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class PerfStatsTest(unittest.TestCase):
    def top_rates(self, rates):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "validator.log"
            counts = 0
            with log.open("w") as output:
                for sample, events in enumerate([0, *rates]):
                    counts += events
                    counter = {
                        "name": "test", "counts": counts, "samples": sample,
                        "now": sample * 1000, "events": events,
                    }
                    print("COUNTER:" + json.dumps(counter), file=output)
            report = subprocess.check_output(
                [sys.executable, Path(__file__).with_name("perf-stats.py"), log], text=True
            )
        for line in report.splitlines():
            if line.strip().startswith("top 5:"):
                return [float(rate) for rate in line.split(":")[1].split()]
        return []

    def test_five_equal_rates(self):
        self.assertEqual(self.top_rates([10] * 5), [10] * 5)

    def test_top_five_cutoffs(self):
        self.assertEqual(self.top_rates([10] * 4), [])
        self.assertEqual(self.top_rates([10] * 6), [10] * 5)
        self.assertEqual(self.top_rates([1, 2, 3, 4, 5, 6, 7]), [7, 6, 5, 4])


if __name__ == "__main__":
    unittest.main()
