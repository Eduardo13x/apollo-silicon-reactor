import io
import json
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from scripts.analysis import selector_check as check


def row(n=12, changed=8, before=4, after=2):
    return dict(pairs=n, changed=changed, wins=changed if before > after else 0,
                losses=changed if before < after else 0, baseline_error=before + 1,
                changed_baseline_error=before, changed_pick_error=after)


def snap(cycle, stats, epoch=1):
    return (epoch, 1, 1), cycle, {"CPU5s": stats}


class SelectorCheck(unittest.TestCase):
    def test_no_false_claim_for_sparse_or_mixed_data(self):
        good, bad = row(), row(before=1, after=4)
        self.assertEqual(check.verdict([good] * 3), "menor error")
        self.assertEqual(check.verdict([good, bad]), "mixto")
        self.assertEqual(check.verdict([bad] * 3), "mayor error")
        self.assertEqual(check.verdict([row(changed=7)]), "muestra corta")
        self.assertEqual(check.verdict([row(changed=0)]), "sin cambios")
        self.assertEqual(check.verdict([row(n=0, changed=0)]), "sin pares")
        self.assertEqual(check.verdict([row(before=0, after=0)]), "empate")

    def test_deltas_are_paired_not_differences_of_averages(self):
        first = row()
        last = {k: 2 * v for k, v in first.items()}
        delta = check.compare(snap(1, first), snap(99, last))
        self.assertEqual(delta["CPU5s"], first)
        with redirect_stdout(io.StringIO()) as output:
            check.render([delta])
        self.assertIn("41.6667 -> 25.0000", output.getvalue())
        self.assertIn("50.0000 -> 25.0000", output.getvalue())

    def test_discontinuity_and_counter_corruption_rejected(self):
        first = snap(10, row())
        for last in (snap(11, row(), 2), first, snap(15, row(n=11)),
                     snap(20, row(before=float("nan")))):
            with self.assertRaises(ValueError):
                check.compare(first, last)
        with self.assertRaises(ValueError):
            check.checked(row(n=1))

    @patch.object(check.subprocess, "run")
    def test_snapshot_schema_and_old_binary(self, run):
        axis = dict(selection_audit=row(), shadow_audit=row())
        cpu = dict(cpu_selection_audit=row(), cpu_capability_revision=1, cpu_audit_since_cycle=1)
        m = dict(kernel_outlook=cpu, cycles=100, daemon_epoch=42, failures=0,
                 native_resource_forecast={k: axis for k in check.NATIVE.values()},
                 pressure_forecast_5s=axis, pressure_forecast_30s=axis)
        run.return_value.stdout = json.dumps({"metrics": m})
        self.assertEqual(len(check.snapshot()[2]), 9)
        m["expert_forecasts"] = dict(generation=0, audit=row(), shadow=row(before=1, after=4))
        run.return_value.stdout = json.dumps({"metrics": m})
        first = check.snapshot()
        self.assertEqual(first[2]["Ens5s-vs-previo"], row())
        self.assertEqual(first[2]["Ens5s-sombra"]["losses"], 8)
        selector = dict(generation=0, audit=row())
        m["resource_experts"] = dict(axes=[dict(selector=selector)] * 5,
                                     response_audit=[row(before=1, after=4)] * 5)
        run.return_value.stdout = json.dumps({"metrics": m})
        resources = check.snapshot()[2]
        self.assertEqual(resources["Ens-CPU"]["wins"], 8)
        self.assertEqual(resources["Act-GPU"]["losses"], 8)
        with redirect_stdout(io.StringIO()) as output:
            check.render([resources])
        watts = next(s for s in output.getvalue().splitlines() if s.startswith("Ens-Watts"))
        self.assertIn("0.5000 -> 0.2500", watts)
        self.assertNotIn("pp", watts)
        selector["generation"] = 7
        run.return_value.stdout = json.dumps({"metrics": m})
        with self.assertRaisesRegex(ValueError, "generaciones"):
            check.snapshot()
        selector["generation"] = 0
        m["resource_experts"]["axes"].pop()
        run.return_value.stdout = json.dumps({"metrics": m})
        with self.assertRaises(ValueError):
            check.snapshot()
        del m["resource_experts"]
        m["expert_forecasts"]["generation"] = 1
        m["cycles"] += 1
        run.return_value.stdout = json.dumps({"metrics": m})
        with self.assertRaises(ValueError):
            check.compare(first, check.snapshot())
        del cpu["cpu_selection_audit"]
        run.return_value.stdout = json.dumps({"metrics": m})
        with self.assertRaises(KeyError):
            check.snapshot()

    def test_shadow_has_no_dispatch_consumer(self):
        root = Path(__file__).resolve().parents[3]
        daemon = root / "src/bin/apollo-optimizerd"
        source = (daemon / "daemon_signal_tick.rs").read_text()
        compact = "".join(source.split())
        score = compact.index(".shadow_audit.record(f.persistence,shadow,value)")
        self.assertLess(compact.index("ifletSome(shadow)=f.shadow"), score)
        self.assertLess(score, compact.index("self.fits[self.context].learn(at,"))
        for path in (daemon / "daemon_dispatch_tick.rs", daemon / "main.rs",
                     root / "crates/apollo-engine/src/engine/execute_actions.rs"):
            self.assertNotIn("shadow_audit", path.read_text())
