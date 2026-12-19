#!/bin/sh
set -eu

case "$1" in
    setup)
        log_dir="$RUNNER_TEMP/fork-sccache"
        mkdir -p "$log_dir"
        {
            echo 'SCCACHE_LOG=sccache::server=debug,sccache::compiler::compiler=debug,sccache::cache::cache=warn,opendal::services=warn'
            echo "SCCACHE_ERROR_LOG=$log_dir/daemon.log"
            echo 'SCCACHE_LOG_MILLIS=1'
        } >> "$GITHUB_ENV"
        ;;
    collect)
        stats="$2"
        mkdir -p fork-sccache
        python3 - "fork-sccache/$stats" <<'PYTHON'
import json
from pathlib import Path
import subprocess
import sys

stats = json.loads(subprocess.check_output(["sccache", "--show-stats", "--stats-format=json"]))
public_fields = ("stats", "cache_size", "max_cache_size", "use_preprocessor_cache_mode", "version")
Path(sys.argv[1]).write_text(json.dumps({key: stats[key] for key in public_fields if key in stats}) + "\n")
PYTHON
        if [ ! -f "$SCCACHE_ERROR_LOG" ]; then
            echo "sccache 未生成日志，跳过日志分析。" >&2
            exit 0
        fi
        scripts/fork/cache_diagnostics.py --log "$SCCACHE_ERROR_LOG" --cwd codex-rs --output fork-sccache/diagnostics.json
        scripts/fork/build_report.py --directory fork-sccache --stats "$stats" --timings codex-rs/target/cargo-timings
        ;;
    *)
        echo 'Usage: sccache-diagnostics.sh setup | collect <stats-filename>' >&2
        exit 2
        ;;
esac
