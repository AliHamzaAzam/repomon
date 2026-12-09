import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import stress  # noqa: E402


class StressLastKnownViolationTests(unittest.TestCase):
    def test_non_exempt_scenarios_report_violation_on_last_known(self):
        cases = [
            ("calm", stress.SCENARIOS["calm"], 1, 10, 1),
            ("tmux_slow", stress.SCENARIOS["tmux_slow"], 2, 10, 2),
            ("tmux_hang", stress.SCENARIOS["tmux_hang"], 1, 10, 1),
            ("tmux_flaky", stress.SCENARIOS["tmux_flaky"], 1, 10, 1),
        ]
        for phase, faults, samples, ok_count, max_lk in cases:
            with self.subTest(phase=phase):
                res = stress.check_healthy_last_known_violation(
                    phase, faults, samples, ok_count, max_lk
                )
                self.assertIsNotNone(res)
                self.assertIn(phase, res)

    def test_cpu_hogs_is_exempt_from_last_known_violation(self):
        res = stress.check_healthy_last_known_violation(
            "cpu_hogs", stress.SCENARIOS["cpu_hogs"], 3, 10, 2
        )
        self.assertIsNone(res)

    def test_starved_band_is_exempt_from_last_known_violation(self):
        res = stress.check_healthy_last_known_violation(
            "starved_band", stress.SCENARIOS["starved_band"], 4, 10, 3
        )
        self.assertIsNone(res)

    def test_git_flaky_is_exempt_from_last_known_violation(self):
        res = stress.check_healthy_last_known_violation(
            "git_flaky", stress.SCENARIOS["git_flaky"], 5, 10, 2
        )
        self.assertIsNone(res)

    def test_zero_last_known_samples_never_violates(self):
        for name, faults in stress.SCENARIOS.items():
            with self.subTest(scenario=name):
                res = stress.check_healthy_last_known_violation(
                    name, faults, 0, 10, 0
                )
                self.assertIsNone(res)


if __name__ == "__main__":
    unittest.main()
