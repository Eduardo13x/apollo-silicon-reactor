import sys
import unittest
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from wake_tail_trial import select_full_wake, select_receipt, stage_profile


def record(epoch=7, cycle=17, arm="true", elapsed=31):
    return (
        "first active control cycle completed after wake "
        f"daemon_epoch={epoch} cycle_count={cycle} "
        f"callback_to_completed_tick_ms=Some({elapsed}) "
        f"tail_io_off_cycle={arm}"
    )


class WakeTailTrial(unittest.TestCase):
    def test_split_census_retains_total_and_does_not_impute_missing_cpu(self):
        receipt = record().replace("tail_io", "callback_to_cycle_start_ms=Some(5) tail_io")
        row = ("wake stage profile daemon_epoch=7 cycle_count=17 wall_cpu_us="
               "pre_drain:4000/340 thaw:1000/na census_hint:100/5 census_cpu:100/50 "
               "census_memory:200/na census_processes:22000/150 census_vm:500/70 "
               "census:100/90 dispatch:1500/100 cleanup:500/90")
        result = stage_profile([receipt, row], 7, 17, 31)
        self.assertEqual(result["slowest_active"], "census_processes")
        self.assertEqual(result["active_us"], 26000)
        self.assertEqual(result["census_total_us"], 23000)
        self.assertEqual(result["stages"]["census_processes"]["off_thread_us"], 21850)
        self.assertIsNone(result["stages"]["census_memory"]["off_thread_us"])

    def test_profile_reconciles_only_current_cycle_excluding_preflight(self):
        receipt = record().replace("tail_io", "callback_to_cycle_start_ms=Some(5) tail_io")
        row = ("wake stage profile daemon_epoch=7 cycle_count=17 wall_cpu_us="
               "pre_drain:4000/340 thaw:1000/na census:23000/1100 dispatch:1500/100 cleanup:500/90")
        self.assertIsNone(stage_profile([receipt], 7, 17, 31))
        other = row.replace("epoch=7", "epoch=6")
        self.assertIsNone(stage_profile([receipt, other], 7, 17, 31))
        result = stage_profile([other, row, receipt], 7, 17, 31)
        self.assertEqual(result["active_us"], 26000)
        self.assertEqual(result["slowest_active"], "census")
        self.assertEqual(result["census_total_us"], 23000)
        self.assertIsNone(result["stages"]["thaw"]["thread_cpu_us"])
        for corrupt in (row.split(" cleanup")[0], row + " thaw:1/0", row.replace("23000", "23")):
            with self.assertRaises(ValueError):
                stage_profile([receipt, corrupt], 7, 17, 31)
        with self.assertRaises(ValueError):
            stage_profile([receipt, row, row], 7, 17, 31)

    def test_requires_one_matching_epoch_cycle_and_arm(self):
        rows = [record(epoch=8), record(cycle=11), record()]
        self.assertEqual(select_receipt(rows, 7, 15, 22, "off-cycle"), (17, 31))
        with self.assertRaises(ValueError):
            select_receipt(rows, 7, 15, 22, "inline")
        with self.assertRaises(ValueError):
            select_receipt(rows + [record(cycle=18, arm="false")], 7, 15, 22, "off-cycle")

    def test_ignores_legacy_receipts_without_an_explicit_arm(self):
        with self.assertRaises(ValueError):
            select_receipt([record().split(" tail_io_off_cycle")[0]], 7, 15, 22, "off-cycle")

    def test_kernel_interval_requires_a_full_wake_without_dark_wakes(self):
        stamp = "2026-12-14 05:28:49 -0700"
        wake_at = datetime.strptime(stamp, "%Y-%m-%d %H:%M:%S %z").timestamp()
        lines = [f"{stamp} Wake   Wake from Deep Idle [CDNVA]",
                 f"{stamp} WakeTime   WakeTime: 0.643 sec"]
        self.assertEqual(select_full_wake(lines, wake_at - 5, wake_at + 5), 643)
        with self.assertRaises(ValueError):
            select_full_wake(lines + [f"{stamp} DarkWake  DarkWake from Deep Idle"],
                             wake_at - 5, wake_at + 5)
