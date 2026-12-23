"""Real Unix socket E2E for the unprivileged Apollo Companion broker.

Requires a locally built debug apollo-companiond. Starts only a temporary
normal-user process with a disposable HOME; never connects to root actuation.
"""

import json
import os
import pathlib
import shutil
import socket
import stat
import subprocess
import tempfile
import time
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[3]
BINARY = pathlib.Path(
    os.environ.get(
        "APOLLO_COMPANIOND_BIN",
        str(ROOT / "target/apollo-adaptive-multicore/debug/apollo-companiond"),
    )
)
SWIFT_SMOKE = ROOT / "apps/apollo-companion/.build/ApolloRealBrokerSmoke"


class CompanionBrokerE2E(unittest.TestCase):
    def setUp(self):
        if not BINARY.is_file():
            self.fail(f"Build the broker before this test: {BINARY}")
        # macOS sockaddr_un.sun_path is only 104 bytes. A short, owned HOME
        # fixture exercises the actual fixed user socket rather than failing
        # the platform path bound before IPC can be tested.
        self.home = tempfile.TemporaryDirectory(prefix="ac-", dir="/private/tmp")
        os.chmod(self.home.name, 0o700)
        self.env = os.environ.copy()
        self.env["HOME"] = self.home.name
        self.path = (
            pathlib.Path(self.home.name)
            / "Library/Application Support/Apollo/companion-v1.sock"
        )
        self.process = None
        self.request_id = 1000
        self.start_broker()

    def tearDown(self):
        self.stop_broker()
        self.home.cleanup()

    def start_broker(self, *, strict_signature=False):
        # Only debug builds support explicitly unverified local transport.
        # Production without real compile-time Developer ID pins fails closed.
        trust_flag = "--test-strict-peer" if strict_signature else "--dev-unverified-peer"
        self.process = subprocess.Popen(
            [str(BINARY), trust_flag, "--max-connections", "100"],
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        # The host can be heavily loaded by an unrelated single Cargo lane;
        # bounded fixture startup is distinct from the broker's own strict
        # HELLO/command deadlines. Never relax IPC/authorization timeouts.
        until = time.monotonic() + 20.0
        while time.monotonic() < until:
            if self.path.exists():
                # The old socket inode may still exist while the new broker
                # validates and removes its stale predecessor.
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                try:
                    probe.settimeout(0.2)
                    probe.connect(str(self.path))
                    break
                except (ConnectionRefusedError, FileNotFoundError):
                    pass
                finally:
                    probe.close()
            if self.process.poll() is not None:
                self.fail(f"broker exited early: {self.process.stderr.read()[:500]}")
            time.sleep(0.01)
        if not self.path.is_socket():
            self.stop_broker()
            self.fail("disposable broker did not create its Unix socket within startup bound")
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.path.parent.stat().st_mode), 0o700)

    def stop_broker(self):
        if self.process is not None:
            self.process.terminate()
            try:
                self.process.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.communicate(timeout=3)
            self.process = None

    def read_reply(self, handle):
        data = bytearray()
        while True:
            byte = handle.recv(1)
            if not byte or len(data) > 32768:
                self.fail("incomplete or unbounded broker reply")
            if byte == b"\n":
                break
            data.extend(byte)
        return json.loads(data)

    def send(self, command, *, wrong_session=False):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(3)
            conn.connect(str(self.path))
            self.request_id += 2
            n = self.request_id
            hello = {
                "schema_version": 1,
                "request_id": n,
                "session": 0,
                "command": {"type": "hello"},
            }
            conn.sendall((json.dumps(hello) + "\n").encode())
            response = self.read_reply(conn)
            self.assertTrue(response["ok"], response)
            self.assertEqual(response["result"]["console_eligibility"],
                             "primary-quartz-session-not-screen-unlock")
            self.assertFalse(response["result"]["screen_unlock_verified"])
            self.assertEqual(response["result"].get("peer_identity"),
                             "kernel-audit-token-uid-and-session-only")
            session = response["result"]["session"]
            self.assertGreater(session, 0)
            request = {
                "schema_version": 1,
                "request_id": n + 1,
                "session": session + 1 if wrong_session else session,
                "command": command,
            }
            conn.sendall((json.dumps(request) + "\n").encode())
            return self.read_reply(conn)

    def test_s01_s04_unsigned_real_unix_peer_denied_before_hello_in_strict_mode(self):
        self.stop_broker()
        self.start_broker(strict_signature=True)
        before = (
            self.path.parent / "behavior-lab-v1.json"
        )
        persisted_before = before.read_bytes() if before.exists() else None
        hello = {
            "schema_version": 1,
            "request_id": 99121,
            "session": 0,
            "command": {"type": "hello"},
        }
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(3)
            conn.connect(str(self.path))
            conn.sendall((json.dumps(hello) + "\n").encode())
            try:
                self.assertEqual(conn.recv(1), b"", "strict broker issued unauthorized hello")
            except ConnectionResetError:
                # Kernel may signal an unconsumed denied frame as ECONNRESET.
                pass
        persisted_after = before.read_bytes() if before.exists() else None
        self.assertEqual(persisted_before, persisted_after)

    def test_s01_default_missing_release_identity_fails_before_creating_socket(self):
        self.stop_broker()
        # SIGTERM of the old disposable fixture can leave its Unix socket
        # inode behind. Do not mistake that stale inode for a new bind.
        if self.path.is_socket():
            self.path.unlink()
        run = subprocess.run(
            [str(BINARY), "--max-connections", "1"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("build-time Developer ID client pin", run.stderr)
        self.assertFalse(self.path.exists(), "unsigned default broker created a socket")

    def grant(self):
        response = self.send(
            {
                "type": "grant-source",
                "source_id": "manual",
                "source_revision": 1,
                "learn": True,
                "recommend": True,
            }
        )
        self.assertTrue(response["ok"], response)

    def grant_simulation(self, source="manual", revision=1):
        return self.send({"type": "grant-simulation", "source_id": source,
                          "source_revision": revision})

    def authority_status(self, source="manual", revision=1):
        return self.send({"type": "source-authority-status",
                          "source_id": source, "source_revision": revision})

    def demonstrate(self, identifier=1, origin="user-demonstration"):
        return self.send(
            {
                "type": "demonstrate",
                "example": {
                    "event_id": identifier,
                    "source_id": "manual",
                    "source_revision": 1,
                    "source_sequence": identifier,
                    "task": "debug",
                    "context": "ambiguous",
                    "strategy": "gather-evidence",
                    "origin": origin,
                    "feedback": "helpful",
                },
            }
        )

    def advise(self):
        return self.send({"type": "advise", "task": "debug", "context": "ambiguous"})

    def test_o01_o02_simulation_grant_has_strict_wire_and_is_not_implicitly_regranted(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        before_state = (self.path.parent / "behavior-lab-v1.json").read_bytes()
        for malformed in (
            {"type": "grant-simulation", "source_id": "manual", "source_revision": 1, "execute": True},
            {"type": "grant-simulation", "source_id": "manual", "source_revision": 1,
             "simulate": True},
            {"type": "revoke-simulation", "source_id": "manual", "dry_run": True},
            {"type": "operation-audit", "include_source_ids": True},
        ):
            denied = self.send(malformed)
            self.assertFalse(denied["ok"], malformed)
            self.assertEqual(denied["error"], "invalid-request")
        self.assertEqual((self.path.parent / "behavior-lab-v1.json").read_bytes(), before_state)
        self.assertEqual(self.grant_simulation(revision=2)["error"],
                         "source-recommend-grant-required")
        granted = self.grant_simulation()
        self.assertTrue(granted["ok"])
        self.assertEqual(granted["operation_receipt"]["effect"], "volatile-grant-only")
        self.assertEqual(self.send({"type": "health"})["result"]["live_simulation_grants"], 1)
        self.grant()  # same revision, but Learn/Recommend regrant is NOT Simulate.
        self.assertEqual(self.send({"type": "health"})["result"]["live_simulation_grants"], 0)
        self.assertFalse(self.send({"type": "revoke-simulation", "source_id": "manual"})["result"]["revoked"])
        self.assertEqual((self.path.parent / "behavior-lab-v1.json").read_bytes(), before_state)

    def test_h01_h06_real_source_authority_exact_scope_revoke_restart_and_wire(self):
        fields = {"type", "broker_instance_id", "authority_epoch", "learn",
                  "recommend", "simulate", "execute", "volatile",
                  "os_user_presence_verified"}
        first = self.authority_status()
        self.assertTrue(first["ok"], first)
        self.assertEqual(set(first["result"]), fields)
        self.assertEqual(first["result"]["type"], "source-authority-status")
        self.assertTrue(first["result"]["volatile"])
        self.assertFalse(first["result"]["os_user_presence_verified"])
        self.assertFalse(first["result"]["execute"])
        for flag in ("learn", "recommend", "simulate"):
            self.assertFalse(first["result"][flag])
        self.assertEqual(first["operation_receipt"]["operation"],
                         "source-authority-status")
        self.assertEqual(first["operation_receipt"]["effect"], "read-only")
        self.assertEqual(first["operation_receipt"]["durable_commit"],
                         "not-applicable")

        for malformed in (
            {"type": "source-authority-status", "source_id": "manual"},
            {"type": "source-authority-status", "source_revision": 1},
            {"type": "source-authority-status", "source_id": "manual",
             "source_revision": 1, "execute": True},
            {"type": "source-authority-status", "source_id": "manual",
             "source_revision": "1"},
        ):
            denied = self.send(malformed)
            self.assertFalse(denied["ok"])
            self.assertEqual(denied["error"], "invalid-request")

        recommend_only_grant = self.send({
            "type": "grant-source", "source_id": "manual",
            "source_revision": 1, "learn": False, "recommend": True,
        })
        self.assertTrue(recommend_only_grant["ok"])
        recommend_only = self.authority_status()["result"]
        self.assertFalse(recommend_only["learn"])
        self.assertTrue(recommend_only["recommend"])
        self.assertFalse(recommend_only["simulate"])
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        state_file = self.path.parent / "behavior-lab-v1.json"
        before_read = state_file.read_bytes()
        current = self.authority_status()
        self.assertTrue(current["result"]["learn"])
        self.assertTrue(current["result"]["recommend"])
        self.assertFalse(current["result"]["simulate"])
        self.assertGreater(current["result"]["authority_epoch"],
                           first["result"]["authority_epoch"])
        self.assertEqual(state_file.read_bytes(), before_read,
                         "read-only authority lookup changed durable state")
        for source, revision in (("manual", 99), ("unknown-source", 1)):
            other = self.authority_status(source, revision)
            self.assertTrue(other["ok"])
            self.assertEqual(set(other["result"]), fields)
            self.assertFalse(other["result"]["learn"])
            self.assertFalse(other["result"]["recommend"])
            self.assertFalse(other["result"]["simulate"])
            self.assertNotIn("source_id", other["result"])
            self.assertNotIn("source_revision", other["result"])

        self.assertTrue(self.grant_simulation()["ok"])
        enabled = self.authority_status()
        self.assertTrue(enabled["result"]["simulate"])
        self.assertFalse(enabled["result"]["execute"])
        self.assertTrue(self.send({"type": "revoke-simulation",
                                   "source_id": "manual"})["ok"])
        revoked_sim = self.authority_status()["result"]
        self.assertTrue(revoked_sim["recommend"])
        self.assertFalse(revoked_sim["simulate"])
        self.assertTrue(self.grant_simulation()["ok"])
        self.grant()  # Regranting Recommend must not restore Simulate.
        self.assertFalse(self.authority_status()["result"]["simulate"])
        self.assertTrue(self.send({"type": "revoke-source",
                                   "source_id": "manual"})["ok"])
        revoked = self.authority_status()["result"]
        self.assertFalse(revoked["learn"])
        self.assertFalse(revoked["recommend"])
        self.assertFalse(revoked["simulate"])
        self.assertEqual(state_file.read_bytes(), before_read)
        self.stop_broker()
        self.start_broker()
        restarted = self.authority_status()["result"]
        self.assertNotEqual(restarted["broker_instance_id"],
                            first["result"]["broker_instance_id"])
        for flag in ("learn", "recommend", "simulate"):
            self.assertFalse(restarted[flag])
        self.assertEqual(state_file.read_bytes(), before_read,
                         "broker restart/authority query rewrote saved model")
        self.assertTrue(self.send({"type": "forget-source", "source_id": "manual"})["ok"])
        after_forget_source = self.authority_status()["result"]
        for flag in ("learn", "recommend", "simulate"):
            self.assertFalse(after_forget_source[flag])
        self.grant()
        self.assertTrue(self.authority_status()["result"]["learn"])
        self.assertTrue(self.send({"type": "forget-all"})["ok"])
        after_forget_all = self.authority_status()["result"]
        for flag in ("learn", "recommend", "simulate"):
            self.assertFalse(after_forget_all[flag])

    def test_h07_swift_typed_exact_authority_real_broker_roundtrip(self):
        self.assertTrue(SWIFT_SMOKE.is_file(), "Compile Foundation Swift real broker smoke")

        def swift_status(*scope):
            proc = subprocess.run(
                [str(SWIFT_SMOKE), str(self.path), "source-authority-status", *scope],
                env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, timeout=10, check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr[-500:])
            value = json.loads(proc.stdout)
            self.assertEqual(value["type"], "source-authority-status")
            self.assertFalse(value["execute"])
            self.assertFalse(value["os_user_presence_verified"])
            self.assertTrue(value["volatile"])
            self.assertNotIn("source_id", value)
            self.assertNotIn("source_revision", value)
            return value

        first = swift_status()
        self.assertFalse(first["learn"])
        self.assertFalse(first["recommend"])
        self.assertFalse(first["simulate"])
        self.grant()
        state_file = self.path.parent / "behavior-lab-v1.json"
        before = state_file.read_bytes()
        current = swift_status("manual", "1")
        self.assertTrue(current["learn"])
        self.assertTrue(current["recommend"])
        self.assertFalse(current["simulate"])
        wrong = swift_status("manual", "99")
        self.assertFalse(wrong["learn"])
        self.assertFalse(wrong["recommend"])
        self.assertFalse(wrong["simulate"])
        self.assertTrue(self.grant_simulation()["ok"])
        self.assertTrue(swift_status()["simulate"])
        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        revoked = swift_status()
        self.assertFalse(revoked["learn"])
        self.assertFalse(revoked["recommend"])
        self.assertFalse(revoked["simulate"])
        self.assertEqual(state_file.read_bytes(), before,
                         "Swift status lookup wrote durable personal state")

    def test_p12_real_unix_prospective_attempt_grant_loss_restart_and_no_causal_credit(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        registered = self.send({"type": "register-trial", "contract": {
            "trial_id": 815, "source_id": "manual", "source_revision": 1,
            "task": "debug", "context": "ambiguous", "metric": "duration-ms",
            "direction": "lower-is-better", "minimum_practical_gain": 10,
            "registered_at_ns": 100,
        }})
        self.assertTrue(registered["ok"], registered)
        unexpected = self.send({
            "type": "start-prospective-task", "trial_id": 815, "source_id": "manual",
            "source_revision": 1, "arm": "advisory", "observed_at_ns": 200,
        })
        self.assertFalse(unexpected["ok"])
        self.assertEqual(unexpected["error"], "invalid-request")
        started = self.send({"type":"start-prospective-task", "trial_id":815,
                             "source_id":"manual", "source_revision":1})
        self.assertTrue(started["ok"], started)
        attempt = started["result"]["attempt"]
        self.assertEqual(attempt["arm"], "manual")
        self.assertEqual(attempt["cohort"], "exploratory")
        self.assertGreater(attempt["issued_at_ns"], 0)
        self.assertFalse(started["result"]["no_action_effect_verified"])
        ident = attempt["attempt_id"]
        denied = self.send({"type": "finish-prospective-task", "attempt_id":ident,
                            "trial_id":815, "issued_at_ns":attempt["issued_at_ns"],
                            "source_id":"manual", "source_revision":1,
                            "reported_value":4, "terminal_at_ns":100})
        self.assertFalse(denied["ok"])
        self.assertEqual(denied["error"], "invalid-request")
        revoked = self.send({"type":"revoke-source", "source_id":"manual"})
        self.assertTrue(revoked["ok"], revoked)
        self.assertEqual(revoked["result"]["censored_open_attempts"], 1)
        self.grant()
        lost = self.send({"type":"finish-prospective-task", "attempt_id":ident,
                          "trial_id":815, "issued_at_ns":attempt["issued_at_ns"],
                          "source_id":"manual", "source_revision":1,
                          "reported_value":5})
        self.assertFalse(lost["ok"])
        self.assertEqual(lost["error"], "task-terminal-rejected")
        evaluation = self.send({"type":"evaluate-prospective-task", "trial_id":815})
        self.assertTrue(evaluation["ok"], evaluation)
        report = evaluation["result"]["evaluation"]
        self.assertEqual(report["censored"], 1)
        self.assertIsNone(report["heldout_gain"])
        for flag in ("causal_verified", "net_benefit_verified",
                     "independently_verified_tasks", "action_authorized", "promoted_to_core"):
            self.assertFalse(report[flag], flag)
        second = self.send({"type":"start-prospective-task", "trial_id":815,
                            "source_id":"manual", "source_revision":1})
        self.assertTrue(second["ok"], second)
        self.assertEqual(second["result"]["attempt"]["arm"], "advisory")
        next_id = second["result"]["attempt"]["attempt_id"]
        self.stop_broker()
        self.start_broker()
        cold = self.send({"type":"evaluate-prospective-task", "trial_id":815})
        self.assertFalse(cold["ok"])
        self.assertEqual(cold["error"], "source-recommend-grant-required")
        self.grant()
        late = self.send({"type":"finish-prospective-task", "attempt_id":next_id,
                          "trial_id":815, "issued_at_ns":second["result"]["attempt"]["issued_at_ns"],
                          "source_id":"manual", "source_revision":1,
                          "reported_value":10})
        self.assertFalse(late["ok"])
        self.assertEqual(late["error"], "task-terminal-rejected")
        restored = self.send({"type":"evaluate-prospective-task", "trial_id":815})
        self.assertTrue(restored["ok"], restored)
        self.assertEqual(restored["result"]["evaluation"]["censored"], 2)
        self.assertFalse(restored["result"]["causal_proof"])

    def test_r81a_real_unix_lost_start_reply_recovery_is_read_only_and_grant_scoped(self):
        self.grant()
        registered = self.send({"type": "register-trial", "contract": {
            "trial_id": 916, "source_id": "manual", "source_revision": 1,
            "task": "debug", "context": "ambiguous", "metric": "quality-percent",
            "direction": "higher-is-better", "minimum_practical_gain": 5,
            "registered_at_ns": 100,
        }})
        self.assertTrue(registered["ok"], registered)
        started = self.send({"type": "start-prospective-task", "trial_id": 916,
                             "source_id": "manual", "source_revision": 1})
        self.assertTrue(started["ok"], started)
        self.assertEqual(started["result"]["metric"], "quality-percent")
        self.assertEqual(started["result"]["task"], "debug")
        self.assertEqual(started["result"]["context"], "ambiguous")
        original = started["result"]["attempt"]
        # Simulate an IPC reply discarded AFTER durable START. A retry must
        # never create a second prospective cohort assignment.
        duplicate = self.send({"type": "start-prospective-task", "trial_id": 916,
                               "source_id": "manual", "source_revision": 1})
        self.assertFalse(duplicate["ok"])
        self.assertEqual(duplicate["error"], "task-start-rejected")
        recovered = self.send({"type": "recover-prospective-task", "trial_id": 916,
                               "source_id": "manual", "source_revision": 1})
        self.assertTrue(recovered["ok"], recovered)
        self.assertEqual(recovered["result"]["attempt"], original)
        self.assertEqual(recovered["result"]["metric"], "quality-percent")
        self.assertEqual(recovered["result"]["task"], "debug")
        self.assertEqual(recovered["result"]["context"], "ambiguous")
        self.assertEqual(recovered["result"]["recovery"], "read-only-original-broker-receipt")
        self.assertFalse(recovered["result"]["action_authorized"])
        denied = self.send({"type": "recover-prospective-task", "trial_id": 916,
                            "source_id": "manual", "source_revision": 2})
        self.assertFalse(denied["ok"])
        self.assertEqual(denied["error"], "source-learn-grant-required")
        denied_scope = self.send({"type": "recover-prospective-task", "trial_id": 917,
                                  "source_id": "manual", "source_revision": 1})
        self.assertFalse(denied_scope["ok"])
        self.assertEqual(denied_scope["error"], "prospective-task-no-open-attempt")
        closed = self.send({"type": "finish-prospective-task",
                            "attempt_id": original["attempt_id"],
                            "trial_id": 916, "issued_at_ns": original["issued_at_ns"],
                            "source_id": "manual", "source_revision": 1,
                            "reported_value": None})
        self.assertTrue(closed["ok"], closed)
        self.assertEqual(closed["result"]["attempt"]["terminal"], "censored")
        evaluated = self.send({"type": "evaluate-prospective-task", "trial_id": 916})
        self.assertTrue(evaluated["ok"], evaluated)
        self.assertEqual(evaluated["result"]["source_id"], "manual")
        self.assertEqual(evaluated["result"]["source_revision"], 1)
        self.assertEqual(evaluated["result"]["task"], "debug")
        self.assertEqual(evaluated["result"]["context"], "ambiguous")
        self.assertEqual(evaluated["result"]["metric"], "quality-percent")
        self.assertFalse(evaluated["result"]["evaluation"]["causal_verified"])
        after = self.send({"type": "recover-prospective-task", "trial_id": 916,
                           "source_id": "manual", "source_revision": 1})
        self.assertFalse(after["ok"])
        self.assertEqual(after["error"], "prospective-task-no-open-attempt")

    def test_r86f_real_unix_recycled_numeric_attempt_rejects_old_trial_and_original_clock(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        def trial(identifier):
            return self.send({"type":"register-trial", "contract": {
                "trial_id":identifier, "source_id":"manual", "source_revision":1,
                "task":"debug", "context":"ambiguous", "metric":"duration-ms",
                "direction":"lower-is-better", "minimum_practical_gain":10,
                "registered_at_ns":100,
            }})
        self.assertTrue(trial(928)["ok"])
        original_result = self.send({"type":"start-prospective-task", "trial_id":928,
                                     "source_id":"manual", "source_revision":1})
        self.assertTrue(original_result["ok"])
        previous = original_result["result"]["attempt"]
        self.assertTrue(self.send({"type":"forget-all"})["ok"])
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        self.assertTrue(trial(929)["ok"])
        later = self.send({"type":"start-prospective-task", "trial_id":929,
                           "source_id":"manual", "source_revision":1})
        self.assertTrue(later["ok"], later)
        current = later["result"]["attempt"]
        self.assertEqual(current["attempt_id"], previous["attempt_id"])
        self.assertNotEqual(current["issued_at_ns"], previous["issued_at_ns"])
        base = {"type":"finish-prospective-task", "attempt_id":current["attempt_id"],
                "source_id":"manual", "source_revision":1,
                "reported_value":40.0}
        for trial_id, issued_at_ns in (
            (928, previous["issued_at_ns"]),
            (929, previous["issued_at_ns"]),
            (928, current["issued_at_ns"]),
        ):
            refused = self.send(dict(base, trial_id=trial_id, issued_at_ns=issued_at_ns))
            self.assertFalse(refused["ok"], refused)
            self.assertEqual(refused["error"], "task-terminal-rejected")
        missing = self.send(dict(base, trial_id=929))
        self.assertFalse(missing["ok"])
        self.assertEqual(missing["error"], "invalid-request")
        open_receipt = self.send({"type":"recover-prospective-task", "trial_id":929,
                                  "source_id":"manual", "source_revision":1})
        self.assertTrue(open_receipt["ok"], open_receipt)
        self.assertEqual(open_receipt["result"]["attempt"]["terminal"], "open")
        complete = self.send(dict(base, trial_id=929, issued_at_ns=current["issued_at_ns"]))
        self.assertTrue(complete["ok"], complete)
        self.assertEqual(complete["result"]["attempt"]["terminal"], "completed")

    def test_o03_o04_two_declared_sources_require_two_simulation_grants(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        second = self.send({"type": "grant-source", "source_id": "manual2",
                            "source_revision": 9, "learn": True, "recommend": True})
        self.assertTrue(second["ok"], second)
        self.assertTrue(self.send({"type": "demonstrate", "example": {
            "event_id": 2, "source_id": "manual2", "source_revision": 9,
            "source_sequence": 1, "task": "debug", "context": "ambiguous",
            "strategy": "gather-evidence", "origin": "user-demonstration",
            "feedback": "helpful",
        }})["ok"])
        # Evidence presentation is newest-first; provenance authorization
        # still covers both source/revisions regardless of display ordering.
        self.assertEqual(self.advise()["result"]["advice"]["imitation"]["evidence_ids"], [2, 1])
        self.assertTrue(self.grant_simulation()["ok"])

        def preview():
            result = self.send({"type": "preview-routine", "task": "debug",
                                "context": "ambiguous"})
            self.assertTrue(result["ok"])
            return result["result"]["draft_id"]

        def replay(identifier):
            return self.send({"type": "replay-synthetic-routine", "draft_id": identifier,
                              "task": "debug", "context": "ambiguous",
                              "fixture": "nominal", "budget_steps": 1})

        first_id = preview()
        incomplete = replay(first_id)
        self.assertFalse(incomplete["ok"])
        self.assertEqual(incomplete["error"], "source-simulation-grant-required")
        self.assertTrue(self.grant_simulation("manual2", 9)["ok"])
        self.assertEqual(replay(first_id)["error"], "stale-routine-preview")
        second_id = preview()
        complete = replay(second_id)
        self.assertTrue(complete["ok"], complete)
        self.assertEqual(complete["result"]["shadow_world"]["transitions_applied"], 1)
        revoked = self.send({"type": "revoke-simulation", "source_id": "manual2"})
        self.assertTrue(revoked["ok"])
        self.assertTrue(revoked["result"]["recommend_grant_unchanged"])
        self.assertEqual(replay(second_id)["error"], "stale-routine-preview")
        self.assertEqual(replay(preview())["error"], "source-simulation-grant-required")

    def test_o03_old_contributing_source_is_not_excluded_by_eight_id_display_cap(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])  # oldest manual event
        self.assertTrue(self.send({"type": "grant-source", "source_id": "manual2",
                                   "source_revision": 9, "learn": True, "recommend": True})["ok"])
        for index in range(2, 10):
            self.assertTrue(self.send({"type": "demonstrate", "example": {
                "event_id": index, "source_id": "manual2", "source_revision": 9,
                "source_sequence": index - 1, "task": "debug", "context": "ambiguous",
                "strategy": "gather-evidence", "origin": "user-demonstration",
                "feedback": "helpful",
            }})["ok"])
        advice = self.advise()["result"]["advice"]["imitation"]
        self.assertEqual(advice["demonstrations"], 9)
        self.assertEqual(len(advice["evidence_ids"]), 8)
        self.assertNotIn(1, advice["evidence_ids"],
                         "fixture must exercise omitted oldest contributing event")
        self.assertTrue(self.grant_simulation("manual2", 9)["ok"])

        def preview():
            return self.send({"type": "preview-routine", "task": "debug",
                              "context": "ambiguous"})["result"]["draft_id"]

        def replay(identifier):
            return self.send({"type": "replay-synthetic-routine", "draft_id": identifier,
                              "task": "debug", "context": "ambiguous",
                              "fixture": "nominal", "budget_steps": 1})

        draft_id = preview()
        denied = replay(draft_id)
        self.assertFalse(denied["ok"], denied)
        self.assertEqual(denied["error"], "source-simulation-grant-required")
        self.assertTrue(self.grant_simulation("manual", 1)["ok"])
        self.assertEqual(replay(draft_id)["error"], "stale-routine-preview")
        approved = replay(preview())
        self.assertTrue(approved["ok"], approved)
        self.assertEqual(approved["result"]["shadow_world"]["transitions_applied"], 1)

    def test_o05_o06_volatile_operation_receipts_survive_only_within_instance(self):
        empty = self.send({"type": "operation-audit"})
        self.assertTrue(empty["ok"])
        self.assertTrue(empty["result"]["volatile"])
        self.assertFalse(empty["result"]["tamper_evident"])
        instance = empty["result"]["broker_instance_id"]
        self.assertEqual(empty["result"]["entries"], [])
        denied = self.demonstrate()
        self.assertFalse(denied["ok"])
        denial_receipt = denied["operation_receipt"]
        self.assertEqual(denial_receipt["decision"], "rejected")
        self.assertEqual(denial_receipt["durable_commit"], "not-committed")
        self.assertFalse(denial_receipt["verified_user_presence"])
        self.grant()
        recorded = self.demonstrate()
        self.assertTrue(recorded["ok"])
        receipt = recorded["operation_receipt"]
        self.assertEqual(receipt["operation"], "demonstrate")
        self.assertEqual(receipt["durable_commit"], "committed")
        self.assertFalse(receipt["causal_proof"])
        self.assertFalse(receipt["real_action_receipt"])
        latest = self.send({"type": "operation-audit"})["result"]
        self.assertEqual(latest["broker_instance_id"], instance)
        self.assertTrue(any(item["request_id"] == receipt["request_id"] for item in latest["entries"]))
        self.assertTrue(any(item["request_id"] == denial_receipt["request_id"] for item in latest["entries"]))
        for item in latest["entries"]:
            self.assertNotIn("source_id", item)
            self.assertNotIn("task", item)
            self.assertFalse(item["verified_user_presence"])
        self.stop_broker()
        self.start_broker()
        again = self.send({"type": "operation-audit"})["result"]
        self.assertNotEqual(again["broker_instance_id"], instance)
        self.assertEqual(again["entries"], [])
        self.assertEqual(self.send({"type": "health"})["result"]["live_simulation_grants"], 0)

    def test_u03_u04_u05_all_zero_field_commands_fail_closed_and_forget_is_not_accidental(self):
        # The initial hello frame is also a zero-argument command. Reject a
        # forged extra key before issuing a session credential.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(3)
            conn.connect(str(self.path))
            malformed_hello = {
                "schema_version": 1, "request_id": 11001, "session": 0,
                "command": {"type": "hello", "source_id": "manual"},
            }
            conn.sendall((json.dumps(malformed_hello) + "\n").encode())
            rejected = self.read_reply(conn)
            self.assertFalse(rejected["ok"])
            self.assertEqual(rejected["error"], "invalid-request")
            self.assertNotIn("session", rejected.get("result") or {})

        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        # Protect BOTH members of the single durable personal snapshot. A
        # malformed destructive command must not erase the trial ledger while
        # leaving the visible learned example intact.
        self.assertTrue(self.send({"type": "register-trial", "contract": {
            "trial_id": 88, "source_id": "manual", "source_revision": 1,
            "task": "debug", "context": "ambiguous", "metric": "duration-ms",
            "direction": "lower-is-better", "minimum_practical_gain": 10,
            "registered_at_ns": 100,
        }})["ok"])
        self.assertTrue(self.send({"type": "record-outcome", "outcome": {
            "outcome_id": 89, "episode_id": 90, "trial_id": 88,
            "source_id": "manual", "source_revision": 1, "sequence": 1,
            "observed_at_ns": 101, "task": "debug", "context": "ambiguous",
            "arm": "manual", "origin": "user-reported", "value": 500,
        }})["ok"])
        self.assertEqual(self.send({"type": "health"})["result"]["recommend_visible_outcomes"], 1)
        state_file = self.path.parent / "behavior-lab-v1.json"
        before = state_file.read_bytes()
        for name in ("system-status", "machine-coverage", "machine-evidence",
                     "health", "forget-all", "hello"):
            forged = self.send({"type": name, "dry_run": True})
            self.assertFalse(forged["ok"], f"{name} accepted an undeclared dry_run flag")
            self.assertEqual(forged["error"], "invalid-request")
        self.assertEqual(state_file.read_bytes(), before,
                         "forged forget-all rewrote or erased the private state")
        self.assertEqual(self.advise()["result"]["advice"]["imitation"]["strategy"],
                         "gather-evidence")
        self.assertEqual(self.send({"type": "health"})["result"]["recommend_visible_outcomes"], 1)
        for name in ("system-status", "machine-coverage", "machine-evidence", "health"):
            legitimate = self.send({"type": name})
            self.assertTrue(legitimate["ok"], name)
        self.assertTrue(self.send({"type": "forget-all"})["ok"])
        self.grant()
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])
        self.assertEqual(self.send({"type": "health"})["result"]["recommend_visible_outcomes"], 0)

    def test_p01_p05_malformed_personal_payload_is_not_echoed_or_persisted(self):
        # Synthetic, non-personal marker. Never pass real text or credentials
        # through this adversarial reject-path test.
        marker = "SYNTHETIC_IPC_REDACTION_SENTINEL_812742"
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        state_file = self.path.parent / "behavior-lab-v1.json"
        before = state_file.read_bytes()
        self.assertNotIn(marker.encode(), before)

        # Malformed HELLO: strict zero-field command and unknown outer fields
        # must not cause a session token or a serialized serde diagnostic.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(3)
            conn.connect(str(self.path))
            malformed_hello = {
                "schema_version": 1,
                "request_id": 81301,
                "session": 0,
                "command": {"type": "hello", "synthetic_secret": marker},
            }
            conn.sendall((json.dumps(malformed_hello) + "\n").encode())
            denied_hello = self.read_reply(conn)
        self.assertFalse(denied_hello["ok"])
        self.assertEqual(denied_hello["error"], "invalid-request")
        self.assertNotIn(marker, json.dumps(denied_hello))
        self.assertNotIn("session", denied_hello.get("result") or {})

        # The malformed destructive request must not touch either the durable
        # model or its paired trial ledger, even after grants were issued.
        for command in (
            {"type": "forget-all", "synthetic_secret": marker},
            {"type": "not-a-command", "synthetic_secret": marker},
        ):
            denied = self.send(command)
            self.assertFalse(denied["ok"])
            self.assertEqual(denied["error"], "invalid-request")
            self.assertNotIn(marker, json.dumps(denied))
            self.assertEqual(state_file.read_bytes(), before)

        # Broken JSON syntax with embedded synthetic marker must also fail
        # without payload reflection or an accidentally issued HELLO.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(3)
            conn.connect(str(self.path))
            broken = ('{"schema_version":1,"request_id":81303,"session":0,'
                      '"command":{"type":"hello"},"canary":"' + marker + '"' + "\n")
            conn.sendall(broken.encode())
            denied_broken = self.read_reply(conn)
        self.assertFalse(denied_broken["ok"])
        self.assertEqual(denied_broken["error"], "invalid-request")
        self.assertNotIn(marker, json.dumps(denied_broken))
        self.assertEqual(state_file.read_bytes(), before)
        self.assertTrue(self.advise()["ok"], "valid read must still work")

        # Only the disposable debug broker is stopped. Read its real stderr
        # after exit, ensuring even the diagnostic path has no body echoes.
        self.process.terminate()
        try:
            _, stderr = self.process.communicate(timeout=3)
        except subprocess.TimeoutExpired:
            self.process.kill()
            _, stderr = self.process.communicate(timeout=3)
        self.process = None
        self.assertNotIn(marker, stderr)
        self.assertEqual(state_file.read_bytes(), before)

    def test_auth_grants_and_replay(self):
        self.assertFalse(self.demonstrate()["ok"])
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        self.assertFalse(self.demonstrate()["ok"])
        answer = self.advise()
        self.assertTrue(answer["ok"])
        self.assertEqual(answer["result"]["advice"]["imitation"]["strategy"], "gather-evidence")
        self.assertFalse(answer["result"]["action_authority"])
        self.assertFalse(self.send({"type": "health"}, wrong_session=True)["ok"])
        self.assertFalse(self.send({"type": "confirm-routine"})["ok"])

    def test_real_swift_client_to_rust_broker_with_revoke_and_forget(self):
        self.assertTrue(
            SWIFT_SMOKE.is_file(),
            f"Compile the macOS Swift transport integration client: {SWIFT_SMOKE}",
        )

        def swift(operation):
            proc = subprocess.run(
                [str(SWIFT_SMOKE), str(self.path), operation],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=5,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr[-500:])
            return json.loads(proc.stdout)

        self.assertEqual(swift("health")["kind"], "broker-health")
        self.assertTrue(swift("grant")["learn"])
        self.assertEqual(swift("demonstrate")["event_count"], 1)
        advice = swift("advise")
        self.assertEqual(advice["advice"]["imitation"]["strategy"], "gather-evidence")
        self.assertTrue(swift("revoke")["revoked"])
        self.assertTrue(swift("advise")["advice"]["insufficient_evidence"])
        self.assertTrue(swift("grant")["recommend"])
        self.assertTrue(swift("forget")["forgotten"])
        self.assertTrue(swift("advise")["advice"]["insufficient_evidence"])

    def test_revoke_forget_and_restart(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])
        self.stop_broker()
        self.start_broker()
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])
        self.grant()
        self.assertEqual(self.advise()["result"]["advice"]["imitation"]["strategy"], "gather-evidence")
        self.assertTrue(self.send({"type": "forget-source", "source_id": "manual"})["ok"])
        self.stop_broker()
        self.start_broker()
        self.grant()
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])

    def test_machine_offline_and_rehearsal_have_no_action_authority(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        system = self.send({"type": "system-status"})
        self.assertTrue(system["ok"], system)
        self.assertFalse(system["result"]["personal_content"])
        self.assertFalse(system["result"]["action_authority"])
        coverage = self.send({"type": "machine-coverage"})
        self.assertFalse(coverage["result"]["private_claims_exposed"])
        goal = self.send({"type": "preview-goal", "task": "debug", "context": "ambiguous"})
        self.assertFalse(goal["result"]["action_available"])
        plan = self.send({"type": "rehearse-routine", "task": "debug", "context": "ambiguous"})
        self.assertTrue(plan["result"]["simulated"])
        self.assertFalse(plan["result"]["execution_enabled"])
        self.assertFalse(plan["result"]["gold_evidence"])

    def test_machine_evidence_read_only_provenance_and_denied_private_fields(self):
        before = self.send({"type": "health"})["result"]
        response = self.send({"type": "machine-evidence"})
        self.assertTrue(response["ok"], response)
        view = response["result"]
        self.assertEqual(view["kind"], "machine-evidence")
        self.assertEqual(view["schema_version"], 1)
        self.assertEqual(view["source"], "daemon-get-metrics")
        self.assertEqual(view["scope"], "aggregate-read-only")
        self.assertEqual(view["evidence_grade"], "operational-aggregate-only")
        self.assertFalse(view["personal_content"])
        self.assertFalse(view["action_authority"])
        self.assertFalse(view["observed_user_benefit"])
        self.assertFalse(view["causal_benefit_proven"])
        self.assertNotIn("entities", view)
        self.assertNotIn("processes", view)
        self.assertNotIn("source_ids", view)
        if not view["available"]:
            self.assertIsNone(view["coverage"])
            self.assertIsNone(view["self_model"])
            self.assertTrue(view["missing"])
        else:
            coverage = view["coverage"]
            self.assertTrue(view["daemon_available"])
            self.assertTrue(view["machine_understanding_available"])
            self.assertFalse(coverage["entire-machine-covered"])
            total = coverage["sources_total"]
            if total is None:
                self.assertIsNone(coverage["verified_source_fraction"])
            else:
                self.assertEqual(total, sum(coverage[key] for key in (
                    "sources_verified", "sources_partial", "sources_unavailable")))
                self.assertGreaterEqual(coverage["verified_source_fraction"], 0)
                self.assertLessEqual(coverage["verified_source_fraction"], 1)
        # The read-only variant has no user-controlled scope or privileged
        # expansion flag, regardless of same-UID client credentials.
        forged = self.send({"type": "machine-evidence", "include_private_processes": True})
        self.assertFalse(forged["ok"])
        self.assertEqual(forged["error"], "invalid-request")
        after = self.send({"type": "health"})["result"]
        self.assertEqual(before["stored_examples"], after["stored_examples"])
        self.assertEqual(before["live_grants"], after["live_grants"])
        self.assertFalse(after["personal_capture_active"])
        self.assertFalse(after["system_actuation_enabled"])

    def test_real_swift_machine_evidence_crosses_authenticated_broker_ipc(self):
        self.assertTrue(SWIFT_SMOKE.is_file(), "Build Foundation Swift real-broker smoke first")
        proc = subprocess.run(
            [str(SWIFT_SMOKE), str(self.path), "machine-evidence"],
            capture_output=True, text=True, timeout=5, check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr[-500:])
        view = json.loads(proc.stdout)
        self.assertEqual(view["kind"], "machine-evidence")
        self.assertEqual(view["source"], "daemon-get-metrics")
        self.assertEqual(view["scope"], "aggregate-read-only")
        self.assertFalse(view["action_authority"])
        self.assertFalse(view["personal_content"])
        self.assertFalse(view["causal_benefit_proven"])
        self.assertFalse(view["observed_user_benefit"])
        if not view["available"]:
            self.assertIsNone(view["coverage"])
            self.assertIsNone(view["self_model"])

    def test_f06_f07_machine_freshness_read_only_cannot_reanimate_private_or_stale_data(self):
        # This is a genuine nonprivileged Unix↔Rust broker test, not a fake
        # privileged daemon/positive machine publisher. Its local socket may
        # have no trusted root daemon; that is an explicit UNKNOWN.
        private = self.path.parent / "behavior-lab-v1.json"
        before_bytes = private.read_bytes() if private.exists() else None
        before_health = self.send({"type": "health"})["result"]
        status = self.send({"type": "system-status"})["result"]
        coverage = self.send({"type": "machine-coverage"})["result"]
        evidence = self.send({"type": "machine-evidence"})["result"]
        self.assertEqual(evidence["kind"], "machine-evidence")
        self.assertEqual(evidence["source"], "daemon-get-metrics")
        self.assertFalse(evidence["personal_content"])
        self.assertFalse(evidence["action_authority"])
        self.assertFalse(evidence["causal_benefit_proven"])
        self.assertFalse(evidence["observed_user_benefit"])
        self.assertIn(evidence["model_freshness"], (
            "unverified", "model-monotonic-watermark-and-epoch"))
        # Different GetMetrics calls can straddle a daemon restart or a
        # freshness deadline; don't pretend they form an atomic snapshot.
        self.assertEqual(coverage["scope"], "aggregate-read-only")
        if not evidence["available"]:
            self.assertIsNone(evidence["coverage"])
            self.assertIsNone(evidence["self_model"])
            self.assertFalse(coverage["available"])
            self.assertIsNone(coverage["machine_understanding"])
            self.assertFalse(status["machine_understanding"]["available"]
                             if status["available"] else False)
        after_bytes = private.read_bytes() if private.exists() else None
        after_health = self.send({"type": "health"})["result"]
        self.assertEqual(before_bytes, after_bytes)
        self.assertEqual(before_health["live_grants"], after_health["live_grants"])
        self.assertEqual(before_health["stored_examples"], after_health["stored_examples"])

    def test_version_bound_shadow_routine_revocation_and_restart(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        preview = self.send({"type": "preview-routine", "task": "debug", "context": "ambiguous"})
        self.assertTrue(preview["ok"], preview)
        draft = preview["result"]
        self.assertEqual(draft["status"], "ready")
        self.assertEqual(draft["typed_steps"][0]["kind"], "imitation")
        self.assertEqual(draft["typed_steps"][0]["evidence_ids"], [1])
        draft_id = draft["draft_id"]
        self.assertIsInstance(draft_id, int)
        self.assertGreater(draft_id, 0)

        def rehearsal(context="ambiguous", identifier=draft_id):
            return self.send({"type": "rehearse-routine", "task": "debug",
                              "context": context, "draft_id": identifier})

        result = rehearsal()
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["result"]["draft_id"], draft_id)
        self.assertTrue(result["result"]["bound_to_prior_preview"])
        self.assertTrue(result["result"]["structural_checks_passed"])
        self.assertFalse(result["result"]["environment_simulated"])
        self.assertEqual(result["result"]["estimated_effect"], "unknown")
        self.assertFalse(result["result"]["execution_enabled"])
        self.assertFalse(result["result"]["real_action_receipt"])
        self.assertFalse(result["result"]["gold_evidence"])
        self.assertIsNone(result["result"]["observed_outcome"])
        self.assertFalse(rehearsal(context="incident")["ok"])
        self.assertEqual(rehearsal(context="incident")["error"], "stale-routine-preview")

        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        revoked = rehearsal()
        self.assertFalse(revoked["ok"])
        self.assertEqual(revoked["error"], "stale-routine-preview")
        self.grant()
        renewed = self.send({"type": "preview-routine", "task": "debug", "context": "ambiguous"})
        renewed_id = renewed["result"]["draft_id"]
        self.stop_broker()
        self.start_broker()
        stale = rehearsal(identifier=renewed_id)
        self.assertFalse(stale["ok"])
        self.assertEqual(stale["error"], "stale-routine-preview")
        unbound = self.send({"type": "rehearse-routine", "task": "debug", "context": "ambiguous"})
        self.assertTrue(unbound["ok"])
        self.assertFalse(unbound["result"]["bound_to_prior_preview"])
        self.assertFalse(unbound["result"]["available"])

    def test_synthetic_fixture_replay_is_bounded_inert_and_revocation_bound(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        preview = self.send({"type": "preview-routine", "task": "debug", "context": "ambiguous"})
        draft_id = preview["result"]["draft_id"]
        self.assertGreater(draft_id, 0)
        before_state = (self.path.parent / "behavior-lab-v1.json").read_bytes()

        # Recommend and an exact preview are still insufficient to run even
        # an inert Shadow replay; this is a separate scoped Simulate grant.
        ungranted = self.send({"type": "replay-synthetic-routine", "draft_id": draft_id,
                               "task": "debug", "context": "ambiguous",
                               "fixture": "nominal", "budget_steps": 1})
        self.assertFalse(ungranted["ok"])
        self.assertEqual(ungranted["error"], "source-simulation-grant-required")
        self.assertEqual(ungranted["operation_receipt"]["effect"], "none-confirmed")
        self.assertEqual((self.path.parent / "behavior-lab-v1.json").read_bytes(), before_state)
        granted = self.grant_simulation()
        self.assertTrue(granted["ok"], granted)
        self.assertFalse(granted["result"]["persisted"])
        # A grant mutation invalidates even a previously valid draft ID.
        self.assertEqual(self.send({"type": "replay-synthetic-routine", "draft_id": draft_id,
                                    "task": "debug", "context": "ambiguous",
                                    "fixture": "nominal", "budget_steps": 1})["error"],
                         "stale-routine-preview")
        draft_id = self.send({"type": "preview-routine", "task": "debug",
                              "context": "ambiguous"})["result"]["draft_id"]

        def replay(fixture="nominal", budget=1, identifier=None, **extra):
            if identifier is None:
                identifier = draft_id
            request = {"type": "replay-synthetic-routine", "draft_id": identifier,
                       "task": "debug", "context": "ambiguous",
                       "fixture": fixture, "budget_steps": budget}
            request.update(extra)
            return self.send(request)

        nominal = replay()
        self.assertTrue(nominal["ok"], nominal)
        report = nominal["result"]
        self.assertEqual(report["kind"], "synthetic-routine-replay")
        self.assertEqual(nominal["operation_receipt"]["effect"], "fictional-shadow-only")
        self.assertEqual(nominal["operation_receipt"]["durable_commit"], "not-applicable")
        self.assertFalse(nominal["operation_receipt"]["real_action_receipt"])
        self.assertEqual(report["draft_id"], draft_id)
        self.assertEqual(report["status"], "shadow-completed")
        self.assertEqual(report["mode"], "synthetic-fixture-only")
        self.assertEqual(report["steps_considered"], 1)
        self.assertEqual(report["synthetic_step_receipts"][0]["status"], "would-consider")
        self.assertTrue(report["synthetic_step_receipts"][0]["synthetic"])
        world = report["shadow_world"]
        self.assertEqual(world["kind"], "closed-memory-only")
        self.assertEqual(world["origin"], "fictional-preset")
        self.assertEqual(world["initial"]["revision"], 0)
        self.assertEqual(world["final_state"]["revision"], 1)
        self.assertEqual(world["transitions_applied"], 1)
        for key in ("real_environment_observed", "user_outcome_observed", "external_effects"):
            self.assertFalse(world[key], key)
        step = report["synthetic_step_receipts"][0]
        self.assertEqual(step["shadow_transition"], "considered-imitation")
        self.assertEqual(step["shadow_before"]["revision"], 0)
        self.assertEqual(step["shadow_after"]["revision"], 1)
        for field in ("environment_simulated", "execution_enabled", "real_action_receipt",
                      "gold_evidence", "causal_proof", "live_machine_data_used", "action_authority"):
            self.assertFalse(report[field], field)
        self.assertIsNone(report["utility_estimate"])
        self.assertIsNone(report["observed_outcome"])
        rejected = replay("blocked-prerequisite")
        self.assertEqual(rejected["result"]["status"], "shadow-rejected")
        self.assertEqual(rejected["result"]["synthetic_step_receipts"][0]["reason"],
                         "synthetic-prerequisite-blocked")
        self.assertEqual(rejected["result"]["shadow_world"]["final_state"],
                         rejected["result"]["shadow_world"]["initial"])
        failed = replay("forced-step-failure")
        self.assertEqual(failed["result"]["synthetic_step_receipts"][0]["status"], "failed")
        self.assertEqual(failed["result"]["shadow_world"]["transitions_applied"], 0)
        cancelled = replay(cancel_before_step=1)
        self.assertEqual(cancelled["result"]["status"], "shadow-cancelled")
        self.assertEqual(cancelled["result"]["steps_considered"], 0)
        self.assertEqual(cancelled["result"]["shadow_world"]["transitions_applied"], 0)
        self.assertEqual(cancelled["result"]["synthetic_step_receipts"][0]["shadow_before"],
                         cancelled["result"]["synthetic_step_receipts"][0]["shadow_after"])
        self.assertFalse(replay(budget=0)["ok"])
        self.assertFalse(replay(budget=9)["ok"])
        self.assertFalse(replay(identifier=0)["ok"])
        self.assertEqual((self.path.parent / "behavior-lab-v1.json").read_bytes(), before_state,
                         "synthetic replay persisted personal behavior or trial data")
        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        revoked = replay()
        self.assertFalse(revoked["ok"])
        self.assertEqual(revoked["error"], "stale-routine-preview")
        self.stop_broker()
        self.start_broker()
        self.assertEqual(replay()["error"], "stale-routine-preview")

    def test_swift_foundation_real_broker_synthetic_fixture_roundtrip(self):
        self.assertTrue(SWIFT_SMOKE.is_file(), "Build Foundation Swift real-broker smoke first")
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])

        def swift(*args, expect_ok=True):
            proc = subprocess.run(
                [str(SWIFT_SMOKE), str(self.path), *args],
                capture_output=True, text=True, timeout=5, check=False,
            )
            if expect_ok:
                self.assertEqual(proc.returncode, 0, proc.stderr[-500:])
                return json.loads(proc.stdout)
            self.assertNotEqual(proc.returncode, 0)
            return proc.stderr

        granted = swift("grant-simulation")
        self.assertTrue(granted["simulate_fiction_only"])
        preview = swift("routine-preview")
        self.assertEqual(preview["kind"], "routine-preview")
        identifier = preview["draft_id"]
        self.assertGreater(identifier, 0)
        result = swift("synthetic-replay", str(identifier), "nominal", "1")
        self.assertEqual(result["kind"], "synthetic-routine-replay")
        self.assertEqual(result["draft_id"], identifier)
        self.assertEqual(result["status"], "shadow-completed")
        self.assertTrue(result["synthetic_fixture_replayed"])
        self.assertFalse(result["execution_enabled"])
        self.assertFalse(result["real_action_receipt"])
        self.assertFalse(result["causal_proof"])
        self.assertFalse(result["environment_simulated"])
        self.assertEqual(result["synthetic_step_receipts"][0]["status"], "would-consider")
        self.assertEqual(result["shadow_world"]["kind"], "closed-memory-only")
        self.assertEqual(result["shadow_world"]["transitions_applied"], 1)
        self.assertFalse(result["shadow_world"]["real_environment_observed"])
        # The typed Swift CLI correctly rejects invalid budgets before they
        # reach the broker; raw Python IPC tests independently assert that the
        # Rust boundary refuses the same untrusted input.
        self.assertIn("budget 1..8", swift("synthetic-replay", str(identifier), "nominal", "0", expect_ok=False))
        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        self.assertIn("BROKER ERROR", swift("synthetic-replay", str(identifier), "nominal", "1", expect_ok=False))

    def test_joint_private_outcomes_survive_restart_only_with_fresh_grants(self):
        self.grant()
        self.assertTrue(self.demonstrate()["ok"])
        registered = self.send({"type": "register-trial", "contract": {
            "trial_id": 55, "source_id": "manual", "source_revision": 1,
            "task": "debug", "context": "ambiguous", "metric": "duration-ms",
            "direction": "lower-is-better", "minimum_practical_gain": 10,
            "registered_at_ns": 100,
        }})
        self.assertTrue(registered["ok"], registered)
        self.assertTrue(registered["result"]["persistent"])
        recorded = self.send({"type": "record-outcome", "outcome": {
            "outcome_id": 11, "episode_id": 11, "trial_id": 55,
            "source_id": "manual", "source_revision": 1, "sequence": 1,
            "observed_at_ns": 101, "task": "debug", "context": "ambiguous",
            "arm": "manual", "origin": "user-reported", "value": 500,
        }})
        self.assertTrue(recorded["ok"], recorded)
        self.assertTrue(recorded["result"]["persisted"])
        self.assertTrue(self.send({"type": "health"})["result"]["trial_outcomes_persisted"])
        self.assertEqual(self.send({"type": "health"})["result"]["recommend_visible_outcomes"], 1)

        self.stop_broker()
        self.start_broker()
        health = self.send({"type": "health"})["result"]
        self.assertTrue(health["trial_outcomes_persisted"])
        self.assertEqual(health["recommend_visible_outcomes"], 0)
        self.assertEqual(health["live_grants"], 0)
        self.assertEqual(health["stored_examples"], 0)
        self.assertEqual(self.send({"type": "evaluate-outcome", "trial_id": 55})["error"],
                         "source-recommend-grant-required")
        self.grant()
        self.assertEqual(self.send({"type": "health"})["result"]["stored_examples"], 1)
        result = self.send({"type": "evaluate-outcome", "trial_id": 55})
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["result"]["evaluation"]["manual"]["count"], 1)
        self.assertFalse(result["result"]["causal_proof"])
        self.assertTrue(self.send({"type": "forget-all"})["ok"])
        self.stop_broker()
        self.start_broker()
        self.grant()
        self.assertEqual(self.send({"type": "evaluate-outcome", "trial_id": 55})["error"],
                         "trial-unavailable")

    def test_legacy_v1_state_migrates_once_without_importing_permissions(self):
        self.stop_broker()
        state = self.path.parent / "behavior-lab-v1.json"
        old = {
            "schema_version": 1,
            "sources": [{"id": "manual", "revision": 1, "last_sequence": 1}],
            "events": [{"event_id": 1, "source_id": "manual", "source_revision": 1,
                        "source_sequence": 1, "task": "debug", "context": "ambiguous",
                        "strategy": "gather-evidence", "origin": "user-demonstration",
                        "feedback": "helpful"}],
            "corrections": [],
        }
        state.write_text(json.dumps(old))
        state.chmod(0o600)
        original = state.read_bytes()
        self.start_broker()
        self.assertEqual(state.read_bytes(), original, "read-only load performed migration write")
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])
        self.grant()
        self.assertEqual(self.advise()["result"]["advice"]["imitation"]["strategy"],
                         "gather-evidence")
        migrated = json.loads(state.read_text())
        self.assertEqual(migrated["schema_version"], 2)
        self.assertEqual(len(migrated["behavior"]["events"]), 1)
        self.assertEqual(len(migrated["trials"]["trials"]), 0)

    def test_stalled_peer_does_not_starve_consent_or_forget(self):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stalled:
            stalled.settimeout(3)
            stalled.connect(str(self.path))
            stalled.sendall(b'{"schema_version":1')
            started = time.monotonic()
            self.grant()
            self.assertTrue(self.demonstrate()["ok"])
            self.assertTrue(
                self.send({"type": "forget-source", "source_id": "manual"})["ok"]
            )
            duration = time.monotonic() - started
            self.assertLess(duration, 1.5, f"stalled peer delayed forget: {duration:.3f}s")

    def test_read_only_query_budget_and_no_automatic_personal_ingest(self):
        def rss_kib():
            reading = subprocess.run(
                ["/bin/ps", "-o", "rss=", "-p", str(self.process.pid)],
                capture_output=True,
                check=True,
                text=True,
            )
            return int(reading.stdout.strip())

        self.assertEqual(self.send({"type": "health"})["result"]["stored_examples"], 0)
        before_kib = rss_kib()
        timings = []
        for _ in range(48):
            start = time.monotonic()
            reply = self.send({"type": "health"})
            timings.append(time.monotonic() - start)
            self.assertFalse(reply["result"]["personal_capture_active"])
            self.assertFalse(reply["result"]["system_actuation_enabled"])
            self.assertEqual(reply["result"]["stored_examples"], 0)
        after_kib = rss_kib()
        p95 = sorted(timings)[int(len(timings) * 0.95)]
        self.assertLess(
            p95, 0.5, f"p95 local health query exceeded 500ms: {p95:.3f}s"
        )
        self.assertLessEqual(
            after_kib - before_kib,
            8192,
            f"unprivileged broker RSS grew more than 8MiB: {after_kib-before_kib}KiB",
        )
        print(
            f"READ-ONLY BUDGET: 48 queries, p95={p95*1000:.1f}ms, "
            f"RSS delta={after_kib-before_kib}KiB, "
            "personal capture=off, execution=off"
        )

    def test_sixteen_stalled_peers_expire_and_do_not_hold_broker_indefinitely(self):
        stalled = []
        started = time.monotonic()
        try:
            for index in range(16):
                conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                conn.settimeout(3)
                conn.connect(str(self.path))
                hello = {
                    "schema_version": 1,
                    "request_id": 800000 + index,
                    "session": 0,
                    "command": {"type": "hello"},
                }
                conn.sendall((json.dumps(hello) + "\n").encode())
                self.assertTrue(self.read_reply(conn)["ok"])
                stalled.append(conn)
            # All connections have consumed a worker and are waiting for the
            # second frame. A single absolute deadline must free the workers
            # even if each peer sends nothing else.
            time.sleep(2.25)
            self.assertTrue(self.send({"type": "health"})["ok"])
            self.assertTrue(self.send({"type": "forget-all"})["ok"])
            self.assertLess(
                time.monotonic() - started,
                3.5,
                "sixteen stalled clients kept the user broker saturated",
            )
        finally:
            for conn in stalled:
                conn.close()

    def test_synthetic_origin_and_trial_report_are_separate(self):
        self.grant()
        self.assertTrue(self.demonstrate(origin="apollo-suggested")["ok"])
        self.assertTrue(self.advise()["result"]["advice"]["insufficient_evidence"])
        self.assertTrue(
            self.send(
                {
                    "type": "register-trial",
                    "contract": {
                        "trial_id": 7,
                        "source_id": "manual",
                        "source_revision": 1,
                        "task": "debug",
                        "context": "ambiguous",
                        "metric": "duration-ms",
                        "direction": "lower-is-better",
                        "minimum_practical_gain": 50,
                        "registered_at_ns": 100,
                    },
                }
            )["ok"]
        )
        simulated = self.send(
            {
                "type": "record-outcome",
                "outcome": {
                    "outcome_id": 100,
                    "episode_id": 100,
                    "trial_id": 7,
                    "source_id": "manual",
                    "source_revision": 1,
                    "sequence": 1,
                    "observed_at_ns": 200,
                    "task": "debug",
                    "context": "ambiguous",
                    "arm": "advisory",
                    "origin": "simulated",
                    "value": 150,
                },
            }
        )
        self.assertFalse(simulated["ok"])
        evaluation = self.send({"type": "evaluate-outcome", "trial_id": 7})
        self.assertEqual(evaluation["result"]["evaluation"]["verdict"], "insufficient-evidence")
        self.assertFalse(evaluation["result"]["causal_proof"])
        self.assertTrue(self.send({"type": "revoke-source", "source_id": "manual"})["ok"])
        revoked = self.send({"type": "evaluate-outcome", "trial_id": 7})
        self.assertFalse(revoked["ok"])
        self.assertEqual(revoked["error"], "source-recommend-grant-required")
        self.assertNotIn("result", revoked)

    def test_real_swift_client_interoperates_with_rust_broker(self):
        if not shutil.which("swiftc"):
            self.skipTest("native Swift toolchain unavailable")
        swift_dir = ROOT / "apps/apollo-companion"
        core = swift_dir / ".build/ApolloCompanionCore.swiftmodule"
        if not core.exists():
            subprocess.run(
                ["bash", str(swift_dir / "Scripts/test-core.sh")],
                cwd=str(ROOT),
                capture_output=True,
                text=True,
                timeout=120,
                check=True,
            )
        runner = swift_dir / ".build/ApolloCompanionInterop"
        subprocess.run(
            [
                "swiftc", "-parse-as-library", "-target", "arm64-apple-macosx13.0",
                "-I", str(swift_dir / ".build"),
                "-L", str(swift_dir / ".build"), "-lApolloCompanionCore",
                "-Xlinker", "-rpath", "-Xlinker", "@executable_path",
                "-o", str(runner),
                str(ROOT / "scripts/analysis/companion_swift_interop.swift"),
            ],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            timeout=90,
            check=True,
        )
        env = self.env.copy()
        env["APOLLO_COMPANION_SOCKET"] = str(self.path)
        probe = subprocess.run(
            [str(runner)], env=env, capture_output=True, text=True, timeout=15
        )
        self.assertEqual(probe.returncode, 0, probe.stderr[:1500])
        self.assertIn("SWIFT-RUST-E2E PASS", probe.stdout)


if __name__ == "__main__":
    unittest.main()
