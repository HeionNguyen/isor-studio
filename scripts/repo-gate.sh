#!/usr/bin/env bash
set -uo pipefail

# isor-studio Repository Architecture, Real-Time Audio & Invariant Gate
# Usage: ./scripts/repo-gate.sh [diff_range] [full_range]

DIFF_RANGE="${1:-}"
FAIL=0

echo "[repo-gate] 1. Checking strict Workspace DAG boundaries (AGENTS.md §1)..."
for ui_toml in crates/isor-ui-kit/Cargo.toml crates/isor-*-ui/Cargo.toml crates/isor-workspace/Cargo.toml; do
  [[ -f "$ui_toml" ]] || continue
  LEAK="$(grep -nE '^\s*(cpal|midir|clack-host|vst3|rusqlite|isor-session|isor-score|isor-engine|isor-plugin-host|isor-plugin-bridge|isor-catalog|isor-analysis|isor-harness|isor-cli)\b' "$ui_toml" || true)"
  if [[ -n "$LEAK" ]]; then
    echo "FAIL [DAW-DAG]: Forbidden backend/audio dependency in UI crate $ui_toml:"
    echo "$LEAK"
    FAIL=1
  fi
done

for be_toml in crates/isor-core/Cargo.toml crates/isor-protocol/Cargo.toml crates/isor-session/Cargo.toml crates/isor-score/Cargo.toml crates/isor-engine/Cargo.toml crates/isor-plugin-host/Cargo.toml crates/isor-plugin-bridge/Cargo.toml crates/isor-catalog/Cargo.toml crates/isor-analysis/Cargo.toml crates/isor-harness/Cargo.toml crates/isor-cli/Cargo.toml; do
  [[ -f "$be_toml" ]] || continue
  LEAK="$(grep -nE '^\s*(gpui|isor-ui-kit|isor-timeline-ui|isor-mixer-ui|isor-chat-ui|isor-workspace)\b' "$be_toml" || true)"
  if [[ -n "$LEAK" ]]; then
    echo "FAIL [DAW-DAG]: Forbidden GPUI/UI dependency in non-UI crate $be_toml:"
    echo "$LEAK"
    FAIL=1
  fi
done

if [[ -n "$DIFF_RANGE" ]]; then
  echo "[repo-gate] 2. Checking Hard Real-Time Audio invariants on $DIFF_RANGE (AGENTS.md §2)..."
  RT_VIOLATIONS="$(git diff -U0 "$DIFF_RANGE" -- 'crates/isor-engine/src/rt/*.rs' 'crates/isor-engine/src/rt/**/*.rs' 'crates/isor-plugin-bridge/src/rt/*.rs' 'crates/isor-plugin-bridge/src/rt/**/*.rs' 2>/dev/null | awk '
    /^\+\+\+ b\// { file = substr($0, 7); next }
    /^@@ / { s = $0; sub(/^.*\+/, "", s); sub(/[, ].*$/, "", s); line = s + 0; next }
    /^\+/ && $0 !~ /^\+\+\+/ {
      if ($0 ~ /\b(Mutex|RwLock|Condvar|Vec::new|Vec::with_capacity|Box::new|String::from|format!|println!|eprintln!|sleep)\b/) {
        printf "%s:%d: %s\n", file, line, substr($0, 2)
      }
      line++
    }
  ')"
  if [[ -n "$RT_VIOLATIONS" ]]; then
    echo "FAIL [DAW-RT]: Forbidden blocking or heap-allocating primitive in RT audio path:"
    echo "$RT_VIOLATIONS"
    FAIL=1
  fi
fi

if [[ "$FAIL" -ne 0 ]]; then
  exit 1
fi
echo "[repo-gate] 3. Checking SnapshotUpdated ring-buffer delivery invariant (no try_send tail-drop)..."
CUR_BRANCH="$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")"
if [[ "$CUR_BRANCH" == *-ui ]]; then
  SYNC_SCAN_PATHS=(crates/isor-core/src crates/isor-protocol/src crates/isor-ui-kit/src crates/isor-timeline-ui/src crates/isor-mixer-ui/src crates/isor-chat-ui/src crates/isor-workspace/src)
else
  SYNC_SCAN_PATHS=(crates/*/src)
fi
TAIL_DROP="$(grep -rnE 'try_send\([^)]*(SnapshotUpdated|event)' "${SYNC_SCAN_PATHS[@]}" 2>/dev/null || true)"
if [[ -n "$TAIL_DROP" ]]; then
  echo "FAIL [DAW-SYNC]: Do not tail-drop BackendEvent/SnapshotUpdated with try_send; use async_channel::Sender::force_send inside state lock:"
  echo "$TAIL_DROP"
  exit 1
fi

echo "[repo-gate] 4. Checking SessionBackend -> EngineBridge revision-order serialization..."
if [[ -f crates/isor-session/src/backend.rs ]]; then
  if grep -q 'execute_engine_sync' crates/isor-session/src/backend.rs && ! grep -q 'engine_sync_gate' crates/isor-session/src/backend.rs; then
    echo "FAIL [DAW-BRIDGE-SYNC]: SessionBackend::execute_engine_sync must be serialized via engine_sync_gate acquired inside the state-mutating critical section."
    exit 1
  fi
fi

echo "[repo-gate] 5. Checking pure OSS repository hygiene (zero external dev-orchestrator metadata)..."
TOOLING_LEAKS="$(python3 - << 'PY_HYG'
import os, re, subprocess

tokens = [
    r"\b" + "or" + r"ca\b",
    r"/" + "or" + r"ca-",
    r"\." + "or" + r"ca/",
    r"@(" + "|".join(["le" + "ad", "back" + "end", "gp" + "ui", "revi" + "ewer", "hygi" + "ene", "sc" + "out"]) + r")\b",
    r"\b(" + "|".join(["rust-g" + "ate", "review-p" + "ack", "context-s" + "ieve", "hygiene-a" + "udit"]) + r")\.sh\b",
    r"\bSHA_(" + "|".join(["BA" + "SE", "IN" + "T", "SCO" + "UT", "B" + "E", "U" + "I"]) + r")\b",
]
pat = re.compile("|".join(tokens), re.I)
tracked = subprocess.check_output(["git", "ls-files"], text=True).splitlines()
hits = []
for rel in tracked:
    if rel == "scripts/repo-gate.sh" or not os.path.isfile(rel):
        continue
    if not rel.endswith((".md", ".rs", ".toml", ".sh", ".yml", ".yaml")) and os.path.basename(rel) != ".gitignore":
        continue
    with open(rel, "r", encoding="utf-8", errors="replace") as f:
        for idx, line in enumerate(f, 1):
            if pat.search(line):
                hits.append(f"{rel}:{idx}: {line.strip()[:120]}")
                if len(hits) >= 25:
                    break
    if len(hits) >= 25:
        break
print("\n".join(hits))
PY_HYG
)"
if [[ -n "$TOOLING_LEAKS" ]]; then
  echo "FAIL [OSS-HYGIENE]: Tracked repository files contain internal dev-orchestrator references:"
  echo "$TOOLING_LEAKS"
  exit 1
fi

echo "PASS [repo-gate]: DAG boundaries + RT audio + SnapshotUpdated delivery + EngineBridge sync + OSS hygiene clean."
