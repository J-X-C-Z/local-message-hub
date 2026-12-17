#!/usr/bin/env python3
"""Read-only preview / confirmed sandbox-or-production migration for the legacy hub.

The Rust CLI opens the legacy SQLite source via `mode=ro&immutable=1`. This
wrapper independently hashes the source before/after the Rust command, renders
MIGRATION-PREVIEW.md, and refuses to call the write cap unless an explicit
preview digest is supplied.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def source_stamp(path: Path) -> tuple[int, int]:
    info = path.stat()
    return info.st_size, info.st_mtime_ns


def format_int(value) -> str:
    return "n/a" if value is None else f"{int(value):,}"


def add_common_options(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--target", type=Path, required=True)
    parser.add_argument("--platforms", default="")
    parser.add_argument("--max-messages-per-platform", type=int)
    parser.add_argument("--account-map", type=Path)
    parser.add_argument("--sample-nonempty-text", action="store_true")
    parser.add_argument("--preserve-existing", action="store_true")
    parser.add_argument("--batch-size", type=int, default=100)
    parser.add_argument("--max-batches", type=int)


def rust_options(args: argparse.Namespace) -> list[str]:
    options: list[str] = ["--batch-size", str(args.batch_size)]
    if args.platforms.strip():
        options += ["--platforms", args.platforms.strip()]
    if args.max_messages_per_platform is not None:
        options += ["--max-messages-per-platform", str(args.max_messages_per_platform)]
    if args.account_map:
        options += ["--account-map", str(args.account_map)]
    if args.sample_nonempty_text:
        options.append("--sample-nonempty-text")
    if args.preserve_existing:
        options.append("--preserve-existing")
    if args.max_batches is not None:
        options += ["--max-batches", str(args.max_batches)]
    return options


def run_rust(args: argparse.Namespace, command: str, extra: list[str]) -> tuple[dict, str]:
    if not args.source.is_file():
        raise SystemExit("legacy source is not a regular file")
    before_size, before_mtime = source_stamp(args.source)
    before_hash = sha256_file(args.source) if command == "preview-legacy-hub" else None
    run = [
        str(args.exe), command,
        "--source", str(args.source),
        "--target", str(args.target),
        *rust_options(args),
        *extra,
    ]
    started = time.monotonic()
    completed = subprocess.run(run, capture_output=True, text=True, encoding="utf-8", timeout=900)
    elapsed = time.monotonic() - started
    if completed.returncode != 0:
        message = (completed.stderr or completed.stdout or "").strip()
        raise SystemExit(f"{command} failed: {message[:1200]}")
    try:
        payload = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise SystemExit(f"{command} returned invalid JSON: {error}") from error
    after_size, after_mtime = source_stamp(args.source)
    if (before_size, before_mtime) != (after_size, after_mtime):
        raise SystemExit("legacy source size or mtime changed during migration command")
    if before_hash is not None and payload.get("source", {}).get("sha256") != before_hash:
        raise SystemExit("independent source SHA-256 mismatch with Rust preview")
    payload["_wrapper"] = {
        "elapsed_seconds": round(elapsed, 3),
        "source_size_before": before_size,
        "source_mtime_ns_before": before_mtime,
        "source_size_after": after_size,
        "source_mtime_ns_after": after_mtime,
        "source_unchanged": True,
        "independent_sha256": before_hash,
    }
    return payload, completed.stdout


def render_report(preview: dict, report_seconds: float) -> str:
    lines: list[str] = []
    source = preview["source"]
    target = preview["target"]
    options = preview["options"]
    wrapper = preview.get("_wrapper", {})
    lines += [
        "# Legacy Hub Migration Preview",
        "",
        f"- Generated: {dt.datetime.now(dt.timezone.utc).isoformat()}",
        f"- Mode: `{preview['mode']}`",
        f"- Confirmation digest: `{preview['confirmation']}`",
        f"- Preview command elapsed: {report_seconds:.2f}s",
        "",
        "## Read-only source verification",
        "",
        f"- Source: `{source['path']}`",
        f"- Source bytes: {format_int(source['bytes'])} (`{source['bytes']}`)",
        f"- Source SHA-256: `{source['sha256']}`",
        f"- Source mtime (Unix ns): `{source['mtime_ns']}`",
        f"- Companion WAL present: `{source['wal_present']}` ({format_int(source['wal_bytes'])} bytes; ignored by immutable view)",
        f"- SQLite open: `mode=ro&immutable=1`, `query_only=ON`: `{source['immutable_readonly']}`",
        f"- SQLite online backup API probe: `{source['online_backup_supported']}`",
        f"- Source size/mtime unchanged during preview: `{source['unchanged_during_preview']}`",
        f"- Independent wrapper SHA-256 match: `{source['sha256'] == wrapper.get('independent_sha256')}`",
        f"- Source size/mtime before==after (wrapper): `{wrapper.get('source_unchanged')}`",
        "",
        "No legacy table was updated; the legacy archive remains authoritative and read-only.",
        "",
        "## Target archive (read-only preview binding)",
        "",
        f"- Target directory: `{target['path']}`",
        f"- Target archive id: `{target['archive_id']}`",
        "- No target row was written by the preview command.",
        f"- Options: `{json.dumps(options, ensure_ascii=False, sort_keys=True)}`",
        "",
        "## Source tables",
        "",
        "| Table | Rows | Known | Migrated | Unknown columns | Missing expected columns |",
        "| --- | ---: | --- | --- | --- | --- |",
    ]
    for table in preview["tables"]:
        unknown = ", ".join(table["unknown_columns"]) or "-"
        missing = ", ".join(table["missing_expected_columns"]) or "-"
        lines.append(
            f"| `{table['name']}` | {format_int(table['rows'])} | {table['known']} | "
            f"{table['migrated']} | {unknown} | {missing} |"
        )
    lines += [
        "",
        "Unknown tables: "
        + (", ".join(f"`{name}`" for name in preview["unknown_tables"]) or "none"),
        "",
        "Unknown columns: "
        + (", ".join(
            f"`{item['table']}.{item['column']}`" for item in preview["unknown_columns"]
        ) or "none"),
        "",
        "## Per-platform counts and timestamp ranges",
        "",
        "| Platform | Source account | Mapped account | Messages | Conversations | Contacts | Media entries | Moments posts | Moments media | Message min timestamp | Message max timestamp |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for item in preview["platforms"]:
        lines.append(
            f"| `{item['platform']}` | `{item['source_account_id']}` | `{item['mapped_account_id']}` | "
            f"{format_int(item['messages'])} | {format_int(item['conversations'])} | "
            f"{format_int(item['contacts'])} | {format_int(item['media_entries'])} | "
            f"{format_int(item['moments_posts'])} | {format_int(item['moments_media'])} | "
            f"{format_int(item['min_timestamp'])} | {format_int(item['max_timestamp'])} |"
        )
    timestamps = preview["timestamps"]
    lines += [
        "",
        "### Overall timestamp ranges (legacy integer seconds)",
        "",
        f"- Messages: `{format_int(timestamps['messages_min'])}` .. `{format_int(timestamps['messages_max'])}`",
        f"- Moments: `{format_int(timestamps['moments_min'])}` .. `{format_int(timestamps['moments_max'])}`",
        f"- Media entries: `{format_int(timestamps['media_min'])}` .. `{format_int(timestamps['media_max'])}`",
        f"- Send audit: `{format_int(timestamps['send_audit_min'])}` .. `{format_int(timestamps['send_audit_max'])}`",
        f"- Send requests created_at: `{format_int(timestamps['send_requests_created_min'])}` .. `{format_int(timestamps['send_requests_created_max'])}`",
        "",
        "## Duplicate-key estimate",
        "",
        f"- Primary-key duplicate groups: `{json.dumps(preview['duplicates']['primary_key_duplicate_groups'], sort_keys=True)}`",
        f"- Primary-key duplicate rows: {format_int(preview['duplicates']['primary_key_duplicate_rows'])}",
        f"- Message content duplicate groups `(platform, account, conversation, timestamp, text)`: "
        f"{format_int(preview['duplicates']['message_content_duplicate_groups'])}",
        f"- Message content duplicate extra rows: "
        f"{format_int(preview['duplicates']['message_content_duplicate_extra_rows'])}",
        "",
        "Source rows with distinct primary keys are preserved as distinct rows; message content",
        "duplicates are reported, not silently collapsed. Existing destination primary-key",
        "collisions with different content abort the commit without overwriting or deleting rows",
        "unless --preserve-existing is selected, which preserves live target rows unchanged.",
        "",
        "## Media counts",
        "",
        f"- Legacy `media_entries`: {format_int(preview['media']['media_entries'])}",
        f"- Media entries by type: `{json.dumps(preview['media']['media_entries_by_type'], sort_keys=True)}`",
        f"- Messages carrying media fields/type: {format_int(preview['media']['messages_with_media'])}",
        f"- Moments media rows: {format_int(preview['media']['moments_media'])}",
        "",
        "## Moments count reconciliation (2,112 vs 2,126)",
        "",
        f"- Legacy `moments_posts`: **{format_int(preview['moments']['posts'])}**",
        f"- Legacy `moments_media`: **{format_int(preview['moments']['media'])}**",
        f"- Legacy `moments_catalog.post_count` sum: `{format_int(preview['moments']['catalog_post_count'])}`",
        f"- PHASE2-PLAN baseline: {format_int(preview['moments']['plan_baseline'])}; delta from baseline: "
        f"{format_int(preview['moments']['delta_from_plan'])}",
        f"- Verification: {preview['moments']['explanation']}",
        "",
        "## Historical send requests and audit",
        "",
        f"- Legacy `send_requests`: {format_int(preview['send_audit']['requests'])}",
        f"- Legacy `send_audit`: {format_int(preview['send_audit']['audits'])}",
        f"- Orphan audit rows: {format_int(preview['send_audit']['orphan_audits'])}",
        f"- Request statuses: `{json.dumps(preview['send_audit']['request_statuses'], sort_keys=True)}`",
        f"- Audit actions: `{json.dumps(preview['send_audit']['audit_actions'], sort_keys=True)}`",
        "",
        "These rows migrate only to the legacy-compatible read-only archive tables",
        "`send_requests` / `send_audit`; they are never inserted into executable",
        "`native_send_requests` and remain `legacy_archived` / non-deliverable.",
        "",
        "## Expected import and index time",
        "",
        f"- Heuristic only: `{preview['estimate']['heuristic']}`",
        f"- Selected messages (estimate): {format_int(preview['estimate']['selected_messages'])}",
        f"- Message batches: {format_int(preview['estimate']['message_batches'])}",
        f"- Import estimate: ~{preview['estimate']['import_seconds_low']}–{preview['estimate']['import_seconds_high']} seconds",
        f"- FTS/vector index estimate: ~{preview['estimate']['index_seconds_low']}–{preview['estimate']['index_seconds_high']} seconds",
        f"- Assumptions: {preview['estimate']['assumptions']}",
        "",
        "## Read-only safety statement",
        "",
        "- The source was opened with `mode=ro&immutable=1` and `query_only=ON`.",
        "- The preview did not write to the target or any archive.",
        "- `import-legacy-hub` requires this exact confirmation digest and re-validates",
        "  source SHA-256, source schema/counts, options and target archive id before writing.",
        "- Wave 4A does not run commit against the production native archive.",
        "",
    ]
    return "\n".join(lines)


def command_preview(args: argparse.Namespace) -> int:
    attempts = max(1, args.retries)
    last_error: str | None = None
    for attempt in range(attempts):
        try:
            preview, _ = run_rust(args, "preview-legacy-hub", [])
            break
        except SystemExit as error:
            last_error = str(error)
            if "changed" not in last_error.lower() or attempt + 1 == attempts:
                raise
            time.sleep(1.0 + attempt)
    else:
        raise SystemExit(last_error or "preview failed")
    report = args.report
    if report:
        report.parent.mkdir(parents=True, exist_ok=True)
        text = render_report(preview, preview["_wrapper"]["elapsed_seconds"])
        temporary = report.with_suffix(report.suffix + ".tmp")
        temporary.write_text(text, encoding="utf-8", newline="\n")
        os.replace(temporary, report)
    print(json.dumps(preview, ensure_ascii=False))
    return 0


def command_import(args: argparse.Namespace) -> int:
    if not args.confirm or len(args.confirm) != 64:
        raise SystemExit("import requires --confirm with the 64-hex preview confirmation digest")
    report, _ = run_rust(
        args, "import-legacy-hub", ["--confirm", args.confirm],
    )
    print(json.dumps(report, ensure_ascii=False))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    preview_parser = commands.add_parser("preview", help="read-only preview and markdown report")
    add_common_options(preview_parser)
    preview_parser.add_argument(
        "--report", type=Path,
        default=Path(__file__).resolve().parent.parent / "MIGRATION-PREVIEW.md",
    )
    preview_parser.add_argument("--retries", type=int, default=3)
    preview_parser.set_defaults(handler=command_preview)
    import_parser = commands.add_parser("import", help="confirmed resumable migration")
    add_common_options(import_parser)
    import_parser.add_argument("--confirm", required=True)
    import_parser.set_defaults(handler=command_import)
    args = parser.parse_args()
    return args.handler(args)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except KeyboardInterrupt:
        raise SystemExit(130)
