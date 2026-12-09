#!/usr/bin/env python3
"""Sync approved sources from a local flexnit-engine to the cloud engine.

Why: resolver search (TPB/ApiBay) is Cloudflare-blocked from datacenter IPs,
so ingestion (search -> candidates -> review -> approve) happens on the
local/residential engine. The hosted engine serves playback/downloads.
This script mirrors locally-approved rows to the cloud engine via the
admin import API, then approves them there.

Usage:
    set FLEXNIT_CLOUD_API_KEY=...        (cloud engine key, never committed)
    python scripts/sync-catalog.py [--dry-run] [--leave-pending]

Defaults: local http://127.0.0.1:8080 (key poc-key), cloud
https://flexnit-streamlink.onrender.com (key from FLEXNIT_CLOUD_API_KEY).
Override with --local-url/--local-key/--cloud-url/--cloud-key.
"""

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request


def call(method, url, key, payload=None, timeout=120):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(
        url,
        data=data,
        method=method,
        headers={"x-api-key": key, "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read().decode() or "{}"
            return r.status, json.loads(raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode() or "{}"
        try:
            return e.code, json.loads(raw)
        except json.JSONDecodeError:
            return e.code, {"error": raw[:300]}


def wait_health(base, key, tries=30, delay=5):
    """Render free tier spins down; first hit can take ~1 minute."""
    for i in range(tries):
        try:
            s, _ = call("GET", f"{base}/api/health", key, timeout=30)
            if s == 200:
                return True
        except Exception:
            pass
        time.sleep(delay)
    return False


IMPORT_FIELDS = (
    "media_key", "tmdb_id", "media_type", "season", "episode", "title",
    "year", "source_url", "quality", "priority", "expected_infohash",
    "expected_size", "expected_runtime_secs", "file_path_hint",
)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--local-url", default="http://127.0.0.1:8080")
    ap.add_argument("--local-key", default="poc-key")
    ap.add_argument("--cloud-url", default="https://flexnit-streamlink.onrender.com")
    ap.add_argument("--cloud-key", default=os.environ.get("FLEXNIT_CLOUD_API_KEY", ""))
    ap.add_argument("--status", default="approved", help="local status to mirror")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--leave-pending", action="store_true", help="do not auto-approve on cloud")
    args = ap.parse_args()

    if not args.cloud_key:
        sys.exit("cloud key missing: set FLEXNIT_CLOUD_API_KEY or pass --cloud-key")

    print(f"cloud health check ({args.cloud_url}) ...", flush=True)
    if not wait_health(args.cloud_url, args.cloud_key):
        sys.exit("cloud engine did not become healthy (cold start may take >2 min on free tier)")

    s, rows = call("GET", f"{args.local_url}/api/admin/sources?status={args.status}", args.local_key, timeout=30)
    if s != 200 or not isinstance(rows, list):
        sys.exit(f"local list failed: HTTP {s} {rows}")
    print(f"local {args.status}: {len(rows)} row(s)")

    imported = skipped = conflicts = 0
    for row in rows:
        key = row["media_key"]
        esc = key.replace(":", "%3A")
        s, existing = call("GET", f"{args.cloud_url}/api/admin/sources/{esc}", args.cloud_key, timeout=60)
        if s == 200:
            if existing.get("source_url") == row.get("source_url"):
                skipped += 1
                print(f"  skip (identical): {key}")
            else:
                conflicts += 1
                print(f"  CONFLICT (different source_url, manual review): {key}")
            continue

        body = {f: row.get(f) for f in IMPORT_FIELDS if row.get(f) is not None}
        if args.dry_run:
            print(f"  would import: {key} ({row.get('title')})")
            imported += 1
            continue
        s, r = call("POST", f"{args.cloud_url}/api/admin/sources", args.cloud_key, body)
        if s != 200:
            conflicts += 1
            print(f"  IMPORT FAILED {key}: HTTP {s} {r}")
            continue
        imported += 1
        if args.leave_pending:
            print(f"  imported (pending): {key}")
        else:
            s2, r2 = call("POST", f"{args.cloud_url}/api/admin/sources/{esc}/approve", args.cloud_key, {})
            print(f"  imported+approved: {key}" if s2 == 200 else f"  imported, approve failed {key}: {s2} {r2}")

    print(f"\ndone: imported={imported} skipped-identical={skipped} conflicts={conflicts}" +
          (" [dry-run]" if args.dry_run else ""))


if __name__ == "__main__":
    main()
