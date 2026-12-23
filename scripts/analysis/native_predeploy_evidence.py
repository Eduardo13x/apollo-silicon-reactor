#!/usr/bin/env python3
"""Read-only live baseline and reproducible *uninstalled* Apollo candidate seal.

No launchctl, sudo, process mutation or daemon start. All outputs remain in
the git-ignored target directory. A source archive includes the existing dirty
tracked/untracked working tree, never silently falling back to HEAD.
"""
import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import time
from datetime import datetime, timezone

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_EVIDENCE = ROOT / "target/apollo-adaptive-multicore/predeploy-evidence"
RELEASE = ROOT / "target/apollo-adaptive-multicore/release"
BUILD_MANIFEST = ROOT / "target/apollo-adaptive-multicore/apollo-build-manifest-v2"
ARTIFACTS = {
    "daemon": RELEASE / "apollo-optimizerd",
    "ctl": RELEASE / "apollo-optimizerctl",
    "context_agent": RELEASE / "apollo-context-agent",
    "web_bridge": RELEASE / "apollo-web-bridge",
    "coreml_model": ROOT / "models/apollo-temporal-v1.mlmodel",
    "context_plist": ROOT / "scripts/com.eduardocortez.apollo-context-agent.plist",
}
LIVE_KEYS = (
    "cycles", "daemon_epoch", "failures", "last_error", "last_cycle_at",
    "daemon_cycle_p95_ms", "p95_cycle_ms", "cpu_mean_busy",
    "cpu_max_busy", "cpu_pegged_fraction", "memory_pressure",
    "ram_used_bytes", "ram_total_bytes", "swap_used_bytes",
    "reverts_applied", "reverts_failed", "effect_ledger_reverts_total",
    "boosts_applied", "qos_errors", "scheduler_jitter_p95_ms",
    "user_interaction_p95_ms", "browser_inp_estimate_ms",
    "perceptual_latency_health", "perceptual_latency_source",
    "perceptual_latency_sample_count", "apollo_overhead_level",
    "memory_pressure_sample_fresh", "coreml_ane_observation",
)


def run(*args, timeout=10):
    return subprocess.check_output(args, cwd=ROOT, timeout=timeout, stderr=subprocess.PIPE)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def now_utc():
    return datetime.now(timezone.utc).isoformat()


def source_entries():
    names = set(run("git", "ls-files", "--cached", "--others", "--exclude-standard", "-z").decode().split("\0")) - {""}
    # The frozen SDD contract directory is ignored by git in this workspace.
    # An auditable source archive must include the actual contract in force.
    for task in ("native-predictive-actuation", "native-process-response"):
        for filename in ("contract.md", "progress.md"):
            names.add(f".superpowers/sdd/2026-11-28-{task}/{filename}")
    names = sorted(names)
    entries = []
    for name in names:
        path = ROOT / name
        if path.is_symlink():
            entries.append({"path": name, "type": "symlink", "target": os.readlink(path)})
        elif path.is_file():
            entries.append({"path": name, "type": "file", "sha256": sha256(path),
                            "executable": bool(path.stat().st_mode & 0o111)})
        else:
            # Deleted tracked paths or unexpected file types must be explicit
            # blockers; do not produce an incomplete source seal.
            raise ValueError(f"not an accessible regular file or symlink: {name}")
    return entries


def archive_source(entries, path):
    with open(path, "wb") as out:
        with gzip.GzipFile(fileobj=out, mode="wb", filename="", mtime=0, compresslevel=6) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as tar:
                for entry in entries:
                    name = entry["path"]
                    info = tarfile.TarInfo(name)
                    info.mtime = 0
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    if entry["type"] == "symlink":
                        info.type = tarfile.SYMTYPE
                        info.linkname = entry["target"]
                        tar.addfile(info)
                    else:
                        info.mode = 0o755 if entry["executable"] else 0o644
                        info.size = (ROOT / name).stat().st_size
                        with open(ROOT / name, "rb") as content:
                            tar.addfile(info, content)


def verified_archive_members(source):
    """Validate every tar member against the original source manifest.

    Never let tarfile.extractall interpret entries, symlinks or path traversal
    on behalf of a privileged tool. This archive is the build's source of truth.
    """
    archive_path = Path(source["archive_path"])
    if sha256(archive_path) != source["archive_sha256"]:
        raise ValueError("source archive hash mismatch")
    expected = {entry["path"]: entry for entry in source["files"]}
    if len(expected) != len(source["files"]):
        raise ValueError("duplicate path in source manifest")
    members = []
    seen = set()
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive:
            name = member.name
            parts = Path(name).parts
            if (name not in expected or name in seen or
                    Path(name).is_absolute() or ".." in parts):
                raise ValueError(f"unexpected, duplicate or escaping archive member: {name}")
            seen.add(name)
            entry = expected[name]
            if entry["type"] == "symlink":
                link = member.linkname
                if (not member.issym() or link != entry["target"] or
                        Path(link).is_absolute() or ".." in Path(link).parts):
                    raise ValueError(f"unsafe or mismatched archived symlink: {name}")
            else:
                if (not member.isfile() or
                        bool(member.mode & 0o111) != entry["executable"]):
                    raise ValueError(f"archive kind/permission mismatch: {name}")
                data = archive.extractfile(member)
                digest = hashlib.sha256()
                for block in iter(lambda: data.read(1024 * 1024), b""):
                    digest.update(block)
                if digest.hexdigest() != entry["sha256"]:
                    raise ValueError(f"archive bytes differ from source manifest: {name}")
            members.append(name)
    if seen != set(expected):
        raise ValueError(f"archive incomplete: {len(set(expected) - seen)} missing")
    return members


def verify_staged_source(source, stage):
    stage = stage.resolve()
    expected = {entry["path"]: entry for entry in source["files"]}
    actual = set()
    def check(path):
        relative = path.relative_to(stage).as_posix()
        if relative not in expected:
            raise ValueError(f"unexpected staged source file: {relative}")
        actual.add(relative)
        entry = expected[relative]
        if entry["type"] == "symlink":
            if not path.is_symlink() or os.readlink(path) != entry["target"]:
                raise ValueError(f"staged symlink mismatch: {relative}")
        elif (not path.is_file() or path.is_symlink() or
              sha256(path) != entry["sha256"] or
              bool(path.stat().st_mode & 0o111) != entry["executable"]):
            raise ValueError(f"staged source mismatch: {relative}")

    for parent, dirs, files in os.walk(stage, topdown=True, followlinks=False):
        base = Path(parent)
        if base == stage:
            # Git may atomically repack and delete loose-object directories
            # during verification. Never traverse .git internals at all.
            dirs[:] = [name for name in dirs if name != ".git"]
        for name in files:
            check(base / name)
        for name in tuple(dirs):
            path = base / name
            if path.is_symlink():
                check(path)
                dirs.remove(name)
    if actual != set(expected):
        raise ValueError(f"staged source incomplete: {len(set(expected) - actual)} missing")
    status = subprocess.check_output(["git", "-C", str(stage), "status", "--porcelain"],
                                     timeout=10).decode().strip()
    if status:
        raise ValueError("staged source Git tree changed after snapshot")
    return subprocess.check_output(
        ["git", "-C", str(stage), "rev-parse", "HEAD"], timeout=10
    ).decode().strip()


def stage_source(source_file, output_parent):
    source = verify_source(source_file)
    verified_archive_members(source)
    output_parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix="sealed-build-source.", dir=output_parent))
    try:
        expected = {entry["path"]: entry for entry in source["files"]}
        seen = set()
        with tarfile.open(source["archive_path"], "r:gz") as archive:
            for member in archive:
                # Recheck on the *extraction* stream as well: the archive
                # path is a regular file in a concurrent working directory,
                # and the previous verification read used a separate FD.
                name = member.name
                if (name not in expected or name in seen or
                        Path(name).is_absolute() or ".." in Path(name).parts):
                    raise ValueError(f"unsafe archive member changed during staging: {name}")
                seen.add(name)
                entry = expected[name]
                if member.issym():
                    if (entry["type"] != "symlink" or
                            member.linkname != entry["target"] or
                            Path(member.linkname).is_absolute() or
                            ".." in Path(member.linkname).parts):
                        raise ValueError(f"unsafe staging symlink: {name}")
                elif not member.isfile() or entry["type"] != "file":
                    raise ValueError(f"unsafe staging member type: {name}")
                file = stage / member.name
                file.parent.mkdir(parents=True, exist_ok=True)
                if member.issym():
                    os.symlink(member.linkname, file)
                else:
                    with open(file, "xb") as dest:
                        original = archive.extractfile(member)
                        for chunk in iter(lambda: original.read(1024 * 1024), b""):
                            dest.write(chunk)
                    file.chmod(0o755 if member.mode & 0o111 else 0o644)
        if seen != set(expected):
            raise ValueError("source archive changed before extraction completed")
        git = lambda *args, env=None: subprocess.check_output(
            ["git", "-C", str(stage), *args], timeout=40, stderr=subprocess.PIPE,
            env=env,
        )
        git("init", "-q")
        git("add", "--force", "-A")
        fixed_env = os.environ.copy()
        fixed_env.update({
            "GIT_AUTHOR_NAME": "Apollo Sealed Candidate",
            "GIT_COMMITTER_NAME": "Apollo Sealed Candidate",
            "GIT_AUTHOR_EMAIL": "apollo-seal@localhost",
            "GIT_COMMITTER_EMAIL": "apollo-seal@localhost",
            "GIT_AUTHOR_DATE": "2000-01-01T00:00:00+0000",
            "GIT_COMMITTER_DATE": "2000-01-01T00:00:00+0000",
        })
        git("commit", "-q", "-m", "Sealed source archive used for candidate build",
            env=fixed_env)
        git_sha = verify_staged_source(source, stage)
        source_folders = []
        for parent, dirs, files in os.walk(stage, topdown=True, followlinks=False):
            base = Path(parent)
            if base == stage:
                dirs[:] = [name for name in dirs if name != ".git"]
            source_folders.append(base)
            for name in files:
                path = base / name
                if not path.is_symlink():
                    path.chmod(0o555 if path.stat().st_mode & 0o111 else 0o444)
        for path in reversed(source_folders):
            path.chmod(0o555)
        # Both source bytes and Git identity are checked again by the caller
        # after Cargo; do not derive source identity from mutable worktree HEAD.
        assert verify_staged_source(source, stage) == git_sha
    except BaseException:
        # An incomplete stage is never eligible for building or sealing.
        import shutil
        shutil.rmtree(stage, ignore_errors=True)
        raise
    return stage


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_name(path.name + ".tmp")
    with open(temp, "w", encoding="utf-8") as handle:
        json.dump(value, handle, sort_keys=True, indent=2)
        handle.write("\n")
    os.replace(temp, path)


def capture_live():
    status = json.loads(run("/usr/local/bin/apollo-optimizerctl", "status", timeout=6))
    if status.get("running") is not True or not isinstance(status.get("metrics"), dict):
        raise ValueError("running live daemon and metrics required")
    pid_matches = run("/usr/bin/pgrep", "-x", "apollo-optimizerd").decode().split()
    if len(pid_matches) != 1:
        raise ValueError(f"expected exactly one installed daemon PID; got {pid_matches!r}")
    pid = int(pid_matches[0])
    ps = run("/bin/ps", "-p", str(pid), "-o", "pid=,ppid=,lstart=,etime=,%cpu=,rss=,command=").decode().strip()
    if "/usr/local/libexec/apollo-optimizerd" not in ps:
        raise ValueError("PID does not reference the installed daemon")
    return {
        "captured_utc": now_utc(),
        "pid": pid,
        "ps": ps,
        "process_started": run("/bin/ps", "-p", str(pid), "-o", "lstart=").decode().strip(),
        "installed_daemon_sha256": sha256(Path("/usr/local/libexec/apollo-optimizerd")),
        "profile": status.get("profile"),
        "thermal_state": status.get("thermal_state"),
        "kill_switch": status.get("kill_switch"),
        "reactor_health": status.get("reactor_health"),
        "metrics": {key: status["metrics"].get(key) for key in LIVE_KEYS},
        "actuation": {key: status["metrics"].get("actuation", {}).get(key)
                      for key in ("applied", "blocked", "failed", "reverted", "pending")},
    }


def baseline(out, interval):
    readings = [capture_live()]
    time.sleep(interval)
    readings.append(capture_live())
    first, second = readings
    if (first["pid"], first["process_started"], first["metrics"]["daemon_epoch"]) != (
            second["pid"], second["process_started"], second["metrics"]["daemon_epoch"]):
        raise ValueError("daemon PID/identity/epoch changed during baseline")
    report = {
        "schema": 1, "source": "installed optimizerctl status + ps (read only)",
        "claim": "operational baseline, NOT impact of candidate",
        "samples": readings,
        "cycles_delta": second["metrics"]["cycles"] - first["metrics"]["cycles"],
        "host": {k: run("/usr/sbin/sysctl", "-n", k).decode().strip()
                 for k in ("machdep.cpu.brand_string", "hw.ncpu", "hw.perflevel0.physicalcpu",
                           "hw.perflevel1.physicalcpu", "hw.memsize")},
    }
    if report["cycles_delta"] <= 0:
        raise ValueError("baseline did not demonstrate cycle progress")
    # Do not replace the previously valid baseline with an unusable reading.
    write_json(out, report)
    print(f"BASELINE_OK {out} epoch={first['metrics']['daemon_epoch']} cycles_delta={report['cycles_delta']}")


def snapshot(out, archive):
    before = source_entries()
    if archive:
        archive_source(before, out.with_suffix(".tar.gz"))
    after = source_entries()
    if before != after:
        raise ValueError("concurrent change detected while recording source archive")
    evidence = {
        "schema": 1, "created_utc": now_utc(),
        "head": run("git", "rev-parse", "HEAD").decode().strip(),
        "worktree_is_dirty": bool(run("git", "status", "--porcelain")),
        "files": before,
        "archive_sha256": sha256(out.with_suffix(".tar.gz")) if archive else None,
        "archive_path": str(out.with_suffix(".tar.gz")) if archive else None,
    }
    write_json(out, evidence)
    if archive:
        verified_archive_members(evidence)
    print(f"SNAPSHOT_OK {out} files={len(before)} archive={evidence['archive_sha256']}")


def verify_source(source_file):
    source = json.loads(source_file.read_text())
    if source.get("schema") != 1 or source.get("files") != source_entries():
        raise ValueError("source snapshot differs from current working tree")
    if run("git", "rev-parse", "HEAD").decode().strip() != source.get("head"):
        raise ValueError("git HEAD changed since source snapshot")
    if not source.get("archive_sha256") or not source.get("archive_path"):
        raise ValueError("source snapshot must include a reproducible archive")
    if sha256(Path(source["archive_path"])) != source["archive_sha256"]:
        raise ValueError("source archive changed since source snapshot")
    verified_archive_members(source)
    return source


def validate_baseline_file(path, check_live=False):
    baseline_data = json.loads(path.read_text())
    samples = baseline_data.get("samples")
    if (baseline_data.get("schema") != 1 or
            not isinstance(samples, list) or len(samples) != 2 or
            not isinstance(baseline_data.get("cycles_delta"), int) or
            baseline_data["cycles_delta"] <= 0):
        raise ValueError("operational baseline schema/progress is invalid")
    first, second = samples
    def identity(entry):
        metrics = entry.get("metrics") or {}
        return (entry.get("pid"), entry.get("process_started"),
                metrics.get("daemon_epoch"), entry.get("installed_daemon_sha256"))
    expected = identity(first)
    if (not isinstance(expected[0], int) or expected[0] <= 0 or
            not expected[1] or not expected[2] or not expected[3] or
            identity(second) != expected):
        raise ValueError("baseline daemon identity/epoch/installed hash is inconsistent")
    if second.get("metrics", {}).get("cycles", 0) - first.get("metrics", {}).get("cycles", 0) != baseline_data["cycles_delta"]:
        raise ValueError("baseline cycle progress is inconsistent")
    if check_live and identity(capture_live()) != expected:
        raise ValueError("installed daemon PID/start/epoch/hash changed since baseline")
    return baseline_data


def verify_build_source(values, source):
    stage_path = values.get("build_source_path")
    stage_sha = values.get("build_source_git_sha")
    if not stage_path or not stage_sha or not Path(stage_path).is_dir():
        raise ValueError("missing immutable staged build source")
    if verify_staged_source(source, Path(stage_path)) != stage_sha:
        raise ValueError("staged Git source commit has changed")
    if (values.get("source_archive_sha256") != source["archive_sha256"]
            or values.get("cargo_lock_sha256") != sha256(ROOT / "Cargo.lock")):
        raise ValueError("build source or dependency lock is inconsistent")
    events_path = values.get("build_cargo_events_path")
    if (not events_path or not values.get("build_cargo_events_sha256") or
            sha256(Path(events_path)) != values["build_cargo_events_sha256"]):
        raise ValueError("missing or changed Cargo executable artifact evidence")
    verify_cargo_artifacts(Path(events_path), RELEASE)


def manifest_values():
    values = {}
    for line in BUILD_MANIFEST.read_text().splitlines():
        if "=" not in line:
            raise ValueError("malformed candidate manifest line")
        key, _, value = line.partition("=")
        if not key or not value or key in values:
            raise ValueError(f"duplicate or incomplete candidate manifest key: {key}")
        values[key] = value
    if values.get("schema") != "4":
        raise ValueError("expected installed build manifest schema 4")
    return values


def verify_cargo_artifacts(events_file, release_dir):
    """Trust actual Cargo compiler-artifact paths, not stale bin filenames."""
    names = {
        "apollo-optimizerd", "apollo-optimizerctl",
        "apollo-context-agent", "apollo-web-bridge",
    }
    found = set()
    with events_file.open(encoding="utf-8") as events:
        for line in events:
            event = json.loads(line)
            if event.get("reason") != "compiler-artifact":
                continue
            target = event.get("target") or {}
            name = target.get("name")
            if name not in names or "bin" not in target.get("kind", []):
                continue
            expected = str(release_dir / name)
            if event.get("executable") != expected:
                raise ValueError(f"Cargo built {name} outside expected release directory")
            if event.get("fresh"):
                raise ValueError(f"Cargo reused a prior candidate executable: {name}")
            found.add(name)
    if found != names:
        raise ValueError(f"missing current-build Cargo executable artifacts: {sorted(names - found)}")


def seal(out, source_file, baseline_file):
    if not baseline_file.is_file():
        raise ValueError("live baseline required for sealed candidate")
    validate_baseline_file(baseline_file, check_live=True)
    source = verify_source(source_file)
    values = manifest_values()
    if (values.get("source_snapshot_sha256") != sha256(source_file)
            or values.get("source_archive_sha256") != source["archive_sha256"]
            or values.get("cargo_lock_sha256") != sha256(ROOT / "Cargo.lock")):
        raise ValueError("release build manifest is not attested to this exact source archive and lock")
    verify_build_source(values, source)
    if values.get("profile") != "adaptive-multicore" or values.get("rust_target_cpu") != "apple-a14":
        raise ValueError("candidate is not the expected M4 portable Apple Silicon profile")
    hashes = {}
    for name, path in ARTIFACTS.items():
        recorded = values.get(name + "_sha256")
        actual = sha256(path)
        if not recorded or recorded != actual:
            raise ValueError(f"candidate artifact mismatch {name}")
        hashes[name] = actual
    report = {
        "schema": 1, "sealed_utc": now_utc(),
        "claim": "predeployment binary candidate, not installed or impact-qualified",
        "source_snapshot_sha256": sha256(source_file),
        "source_snapshot": str(source_file),
        "live_baseline_sha256": sha256(baseline_file),
        "live_baseline_path": str(baseline_file),
        "head": source["head"], "source_dirty": source["worktree_is_dirty"],
        "build_manifest_sha256": sha256(BUILD_MANIFEST),
        "build_manifest": values, "artifacts_sha256": hashes,
        "release_gate_immutable_tuple_eligible": not source["worktree_is_dirty"],
        "installed_daemon_untouched": True,
    }
    write_json(out, report)
    print(f"SEALED_OK {out} gate_immutable_eligible={report['release_gate_immutable_tuple_eligible']}")


def verify(candidate):
    seal_data = json.loads(candidate.read_text())
    source_file = Path(seal_data["source_snapshot"])
    source = verify_source(source_file)
    if sha256(source_file) != seal_data["source_snapshot_sha256"]:
        raise ValueError("source snapshot mismatch")
    if sha256(BUILD_MANIFEST) != seal_data["build_manifest_sha256"]:
        raise ValueError("build manifest changed")
    baseline_file = Path(seal_data["live_baseline_path"])
    if sha256(baseline_file) != seal_data["live_baseline_sha256"]:
        raise ValueError("operational baseline changed after candidate seal")
    validate_baseline_file(baseline_file, check_live=True)
    values = manifest_values()
    if (values.get("source_snapshot_sha256") != sha256(source_file)
            or values.get("source_archive_sha256") != source["archive_sha256"]
            or values.get("cargo_lock_sha256") != sha256(ROOT / "Cargo.lock")):
        raise ValueError("candidate manifest lost its source or dependency-lock identity")
    verify_build_source(values, source)
    for name, path in ARTIFACTS.items():
        if sha256(path) != seal_data["artifacts_sha256"][name]:
            raise ValueError(f"artifact changed: {name}")
    if source.get("archive_sha256") and sha256(Path(source["archive_path"])) != source["archive_sha256"]:
        raise ValueError("source archive mismatch")
    print(f"VERIFY_OK {candidate}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    base = sub.add_parser("baseline")
    base.add_argument("--out", type=Path, default=DEFAULT_EVIDENCE / "baseline.json")
    base.add_argument("--interval", type=float, default=3)
    snap = sub.add_parser("snapshot")
    snap.add_argument("--out", type=Path, default=DEFAULT_EVIDENCE / "source.json")
    snap.add_argument("--archive", action="store_true")
    source_check = sub.add_parser("verify-source")
    source_check.add_argument("--source", type=Path, default=DEFAULT_EVIDENCE / "source.json")
    stage = sub.add_parser("stage")
    stage.add_argument("--source", type=Path, default=DEFAULT_EVIDENCE / "source.json")
    stage.add_argument("--parent", type=Path, default=DEFAULT_EVIDENCE)
    stage_check = sub.add_parser("verify-staged")
    stage_check.add_argument("--source", type=Path, default=DEFAULT_EVIDENCE / "source.json")
    stage_check.add_argument("--stage", type=Path, required=True)
    cargo_check = sub.add_parser("verify-cargo")
    cargo_check.add_argument("--events", type=Path, required=True)
    cargo_check.add_argument("--release", type=Path, default=RELEASE)
    sealed = sub.add_parser("seal")
    sealed.add_argument("--out", type=Path, default=DEFAULT_EVIDENCE / "candidate.json")
    sealed.add_argument("--source", type=Path, default=DEFAULT_EVIDENCE / "source.json")
    sealed.add_argument("--baseline", type=Path, default=DEFAULT_EVIDENCE / "baseline.json")
    check = sub.add_parser("verify")
    check.add_argument("--candidate", type=Path, default=DEFAULT_EVIDENCE / "candidate.json")
    args = parser.parse_args()
    try:
        if args.action == "baseline":
            baseline(args.out, args.interval)
        elif args.action == "snapshot":
            snapshot(args.out, args.archive)
        elif args.action == "verify-source":
            source = verify_source(args.source)
            print(f"SOURCE_VERIFIED {args.source} files={len(source['files'])} archive={source['archive_sha256']}")
        elif args.action == "stage":
            print(stage_source(args.source, args.parent))
        elif args.action == "verify-staged":
            source = verify_source(args.source)
            print(f"STAGED_SOURCE_VERIFIED {verify_staged_source(source, args.stage)} {args.stage}")
        elif args.action == "verify-cargo":
            verify_cargo_artifacts(args.events, args.release)
            print(f"CARGO_ARTIFACTS_VERIFIED {args.events}")
        elif args.action == "seal":
            seal(args.out, args.source, args.baseline)
        else:
            verify(args.candidate)
    except (OSError, ValueError, subprocess.SubprocessError, KeyError, TypeError) as exc:
        print(f"EVIDENCE_FAILED: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
