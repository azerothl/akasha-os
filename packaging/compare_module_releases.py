#!/usr/bin/env python3
"""Compare the release-cost artifacts of a full build and a strict reuse run."""

from __future__ import annotations

import argparse
from datetime import datetime
import json
from pathlib import Path
import re

from module_pack_release import MODULES, PLATFORMS


HISTORY = (Path(__file__).resolve().parents[1]
           / "docs/tickets/evidence/release-cost-2026-10-14-recovered.json")
PHASES = ("native-build", "module-pack-restore", "wasm-modules", "wasm-build", "module-pack-archives",
          "package-assembly", "archive-compression", "package-verification", "package-build")
SETUP = {
    "windows": ("Install Rust", "Install Ninja", "Install CUDA Toolkit 12.4"),
    "linux": ("Install Rust", "Install build deps"),
    "macos": ("Install Rust",),
}
OPTIONAL = {"canvas", "create", "illustration-studio"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def index_by(rows, key):
    result = {}
    for row in rows:
        name = row[key]
        require(name not in result, f"duplicate {key}: {name}")
        result[name] = row
    return result


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def load_run(directory):
    reports = index_by((read_json(p) for p in directory.rglob("release-cost-*.json")), "platform")
    require(reports.keys() == PLATFORMS, f"{directory}: expected one report per platform")
    first = next(iter(reports.values()))
    keys = ("repository", "module_pack_release_tag", "run_id", "run_attempt", "commit",
            "cache_profile_requested", "module_reuse_mode")
    info = {key: first[key] for key in keys}
    require(all(report["schema_version"] == 1 and all(report[key] == value for key, value in info.items())
                for report in reports.values()), f"{directory}: mixed executions or report versions")
    require(all(isinstance(value, str) for value in info.values())
            and re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", info["repository"])
            and re.fullmatch(r"v[0-9A-Za-z._-]+", info["module_pack_release_tag"])
            and re.fullmatch(r"[a-f0-9]{40}", info["commit"])
            and all(re.fullmatch("[1-9][0-9]*", info[key]) for key in ("run_id", "run_attempt"))
            and info["cache_profile_requested"] in {"cold", "reuse"},
            f"{directory}: invalid release metadata")

    jobs = {}
    if (directory / "jobs.json").exists():
        jobs = index_by((job for job in read_json(directory / "jobs.json")["jobs"]
                         if job["name"] in SETUP), "name")
        require(jobs.keys() == SETUP.keys(), f"{directory}: incomplete platform jobs")
        for job in jobs.values():
            require(str(job["run_id"]) == info["run_id"] and job["head_sha"] == info["commit"]
                    and str(job["run_attempt"]) == info["run_attempt"] and job["conclusion"] == "success",
                    f"{directory}: job does not match successful run and attempt")
    return info, reports, jobs


def checked_packs(report, source_tag):
    platform = report["platform"]
    packs = index_by(report["module_packs"], "module")
    decisions = index_by(report["module_reuse"], "module")
    require(packs.keys() == decisions.keys() == MODULES, f"{platform}: expected six official packs and decisions")
    for module, pack in packs.items():
        row = decisions[module]
        inputs = pack["input_sha256"]
        require(re.fullmatch("[a-f0-9]{64}", inputs) and re.fullmatch("[a-f0-9]{64}", pack["sha256"])
                and type(pack["bytes"]) is int and pack["bytes"] > 0 and pack["version"]
                and pack["optional"] is (module in OPTIONAL)
                and pack["asset"] == f"aos-module-{module}-{platform}-{inputs}.zip",
                f"{platform}/{module}: invalid pack metadata")
        require(row["platform"] == platform and row["mode"] == report["module_reuse_mode"]
                and row["input_sha256"] == inputs, f"{platform}/{module}: inconsistent reuse record")
        if source_tag is None:
            require(row["outcome"] == "build", f"{platform}/{module}: baseline must build every pack")
        else:
            require(row["outcome"] == "restored" and row["source_release"] == source_tag
                    and row["archive_sha256"] == "sha256:" + pack["sha256"],
                    f"{platform}/{module}: missing exact restoration from {source_tag}")
    return packs


def setup_times(job):
    steps = index_by((s for s in job["steps"] if s["name"] in SETUP[job["name"]]
                      and s["conclusion"] == "success"), "name")
    result = {}
    for name, step in steps.items():
        start, end = (datetime.fromisoformat(step[key].replace("Z", "+00:00"))
                      for key in ("started_at", "completed_at"))
        result[name] = round((end - start).total_seconds() * 1000)
    return result


def historical(rows, system, profile):
    row = next(item for item in rows if item["name"] == f"{profile}-{system}")
    text = row["markdown_report"]
    size = int(re.search(r"\(([\d,]+) bytes\)", text).group(1).replace(",", ""))
    times = {key: round(float(value) * 1000) for key, value in
             re.findall(r"^\| `([\w-]+)` \| ([\d.]+) s \|", text, re.M)}
    if row["name"] == "cold-linux":
        # These three wrapper timers reported zero under sh. See #444.
        for phase in ("package-build", "archive-compression", "package-verification"):
            times.pop(phase, None)
    return size, times | setup_times(row["job_metadata"])


def timings(report, job):
    rows = index_by(report["timings"], "phase")
    result = {key: row["duration_ms"] for key, row in rows.items() if key in PHASES}
    result["module_pack_verification_ms"] = report["module_pack_verification_ms"]
    if job:
        result.update(setup_times(job))
    require(all(type(v) is int and v >= 0 for v in result.values()), "invalid duration")
    return result


def metric(before, after, historical_value=None):
    return {"build": before, "reuse": after, "baseline_444": historical_value,
            "reuse_minus_build": None if before is None or after is None else after - before}


def compare(build_dir, reuse_dir, require_timings=False):
    base, builds, base_jobs = load_run(build_dir)
    target, reused, target_jobs = load_run(reuse_dir)
    require(base["repository"] == target["repository"]
            and base["cache_profile_requested"] == target["cache_profile_requested"]
            and base["run_id"] != target["run_id"]
            and base["module_pack_release_tag"] != target["module_pack_release_tag"]
            and base["module_reuse_mode"] in {"off", "prefer"}
            and target["module_reuse_mode"] == "require", "incomparable release runs or reuse modes")
    history = read_json(HISTORY)
    results = {}
    for platform in sorted(PLATFORMS):
        before, after = builds[platform], reused[platform]
        system = platform.split("-")[0]
        packs = checked_packs(before, None)
        restored = checked_packs(after, base["module_pack_release_tag"])
        for module in sorted(packs):
            require(packs[module] == restored[module], f"{platform}/{module}: pack changed between runs")
        for report in (before, after):
            archive = report["archive"]
            require(type(archive["bytes"]) is int and archive["bytes"] > 0
                    and re.fullmatch("[a-f0-9]{64}", archive["sha256"])
                    and archive["path"].endswith(".tar.gz" if system == "linux" else ".zip"),
                    f"{platform}: invalid archive metadata")
        old_size, old = historical(history["reports"], system, base["cache_profile_requested"])
        left = timings(before, base_jobs.get(system))
        right = timings(after, target_jobs.get(system))
        names = (*SETUP[system], *PHASES, "module_pack_verification_ms")
        missing = [k for k in names if k not in left or k not in right]
        require(not require_timings or not missing, f"{platform}: incomplete timings {missing}")
        results[platform] = {
            "base_archive_bytes": metric(before["archive"]["bytes"], after["archive"]["bytes"], old_size),
            "optional_download_bytes": sum(pack["bytes"] for pack in packs.values() if pack["optional"]),
            "restored_packs": packs,
            "missing_timings": missing,
            "timings_ms": {k: metric(left.get(k), right.get(k), old.get(k)) for k in names},
        }
    return {"build": base, "reuse": target, "baseline_444_date": history["measured_on"],
            "platforms": results}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build_dir", type=Path)
    parser.add_argument("reuse_dir", type=Path)
    parser.add_argument("--require-timings", action="store_true",
                        help="fail unless both runs include all phase and toolchain timings")
    args = parser.parse_args()
    try:
        result = compare(args.build_dir, args.reuse_dir, args.require_timings)
    except (OSError, KeyError, TypeError, ValueError, AttributeError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
